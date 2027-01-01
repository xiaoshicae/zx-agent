//! 本机上的命令与文件。

use std::fs::{File, Metadata};
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::capture::{Capture, await_end, collect, stop_child};
use super::environment::machine_section;
use super::{
    CommandOutput, Executor, SHELL, ShellCommand, directory_read_error, directory_write_error, over_limit_error,
    special_file_error,
};
use crate::builtin::files::{Unreadable, read_regular};

/// 以 agent 子进程的形式、用 `PATH` 上找到的 `bash` 运行命令，并直接读写文件。
///
/// 每条命令是自己进程组的组长，命令结束、超时或被取消时整个进程组被杀死。离开进程组的进程（例如用
/// `setsid` 或变成守护进程）不受追踪，可能比命令活得更久：本机没有可移植的办法找到它。
/// 不允许这种情况时使用 [`super::ContainerExecutor`]。
#[derive(Clone, Debug, Default)]
pub struct LocalExecutor {
    /// 每条命令运行前删除的环境变量，例如存放 API key 的变量。否则命令会继承 agent 的全部环境变量，
    /// `env` 或 `echo $NAME` 就会把密钥放进工具结果。
    pub hidden_env: Vec<String>,
}

/// 在进程组收到信号之前一直持有它，包括 future 被丢弃的路径。
struct ProcessGroup(Option<u32>);

impl ProcessGroup {
    fn kill(&mut self) {
        let pid = self.0.take();
        #[cfg(unix)]
        // 子进程的 PID 总能放进 pid_t；放不进的也无法发信号。
        if let Some(pid) = pid.and_then(|pid| libc::pid_t::try_from(pid).ok()) {
            // SAFETY: kill(2) 没有内存安全方面的前提条件。子进程是这个进程组的组长，所以负的 PID
            // 指向它的管道与后代进程。ESRCH 只表示进程组已经结束，而那正是目的。
            unsafe {
                // 先冻结进程组：否则正在死去的管道子进程可能在 SIGKILL 到达之前唤醒 shell，
                // 让它运行下一条命令。
                libc::kill(-pid, libc::SIGSTOP);
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        // 其他平台仍然通过 kill_on_drop/start_kill 终止子进程。
        #[cfg(not(unix))]
        let _ = pid;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

#[async_trait]
impl Executor for LocalExecutor {
    /// 本机：操作系统及版本、时间与工作目录。
    fn environment_section(&self, cwd: &Path) -> String {
        machine_section(cwd)
    }

    async fn run(&self, request: &ShellCommand<'_>, cancel: &CancellationToken) -> Result<CommandOutput, String> {
        let mut command = Command::new(SHELL);
        command
            .arg("-c")
            .arg(request.command)
            .current_dir(request.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in &self.hidden_env {
            command.env_remove(name);
        }
        // 成为新进程组的组长，这样超时时能停止管道与后台子进程。
        #[cfg(unix)]
        command.process_group(0);
        // 工作目录不在时，错误与找不到 shell 的一样，所以把它也写出来。
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start {SHELL} in {}: {e}", request.cwd.display()))?;
        let mut group = ProcessGroup(child.id());
        let stdout = Capture::spawn(child.stdout.take());
        let stderr = Capture::spawn(child.stderr.take());
        let end = await_end(&mut child, request.timeout, cancel).await;
        // 正常退出后也杀死进程组：否则后台子进程（`cmd &`）会比调用和 agent 活得更久。
        // 这也会关闭它们持有的输出管道，让读取不必等到排空超时。离开了进程组的子进程管不到。
        group.kill();
        stop_child(&mut child).await;
        Ok(collect(stdout, stderr, end).await)
    }

    async fn read_file(&self, path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
        read_regular(path, max_bytes)
            .await
            .map_err(|unreadable| match unreadable {
                Unreadable::Io(error) => format!("cannot read {}: {error}", path.display()),
                Unreadable::Directory => directory_read_error(path),
                Unreadable::Special => special_file_error(path),
                Unreadable::Over => over_limit_error(path, max_bytes),
            })
    }

    async fn write_file(&self, path: &Path, contents: Vec<u8>) -> Result<(), String> {
        let display = path.display();
        match tokio::fs::metadata(path).await {
            Ok(meta) => check_regular_file(path, &meta)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|e| format!("cannot create the directory {}: {e}", parent.display()))?;
                }
            }
            Err(error) => return Err(format!("cannot write {display}: {error}")),
        }
        let target = path.to_path_buf();
        // 整个写入是阻塞线程上的一步，没有什么能打断它：一旦开始就运行到结束，无论这个 future
        // 被丢弃（被取消的运行会丢弃它的调用）还是运行时关闭。如果在这里一步步地做，
        // 原地写入的两步之间被丢弃会让文件变空或被截短。
        let written = tokio::task::spawn_blocking(move || overwrite_regular_file(&target, &contents)).await;
        match written {
            Ok(result) => result,
            // 线程从未执行写入，或者在写入中 panic 了。
            Err(error) => Err(format!(
                "cannot write {display}: the write did not run to its end: {error}"
            )),
        }
    }
}

/// 把 `path` 处文件的内容替换为 `bytes`，文件不存在时创建，不是普通文件时拒绝：按
/// [`Executor::write_file`] 的说法，改名替换到原位（[`replace`]）或原地写入。
fn overwrite_regular_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let link = match std::fs::symlink_metadata(path) {
        Ok(found) => Some(found.file_type().is_symlink()),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(unwritable(path, &error)),
    };
    let file = match link {
        None => match replace(path, None, bytes)? {
            Replacement::Done => return Ok(()),
            Replacement::InPlace => open_regular_file(path)?.0,
        },
        Some(is_link) => {
            // 按原地写入的方式打开，这样不允许写的文件无论用哪种方式写都会被拒绝。
            let (file, metadata) = open_regular_file(path)?;
            if !is_link && let Replacement::Done = replace(path, Some(&metadata), bytes)? {
                return Ok(());
            }
            file
        }
    };
    write_in_place(file, path, bytes)
}

/// 写 `path` 失败、出错为 `error` 时的错误。
fn unwritable(path: &Path, error: &std::io::Error) -> String {
    format!("cannot write {}: {error}", path.display())
}

/// `path` 处的文件（以写方式打开、不截断，不存在时创建）及其元数据。与 `files`
/// 中的读取一样以非阻塞方式打开：以写方式打开 FIFO 会等待读者。不是普通文件时失败。
fn open_regular_file(path: &Path) -> Result<(File, Metadata), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options.open(path).map_err(|e| unwritable(path, &e))?;
    let metadata = file.metadata().map_err(|e| unwritable(path, &e))?;
    check_regular_file(path, &metadata)?;
    Ok((file, metadata))
}

/// 原地把从 `path` 打开的普通文件 `file` 的内容替换为 `bytes`。
fn write_in_place(mut file: File, path: &Path, bytes: &[u8]) -> Result<(), String> {
    file.set_len(0).map_err(|e| unwritable(path, &e))?;
    file.write_all(bytes).map_err(|e| unwritable(path, &e))
}

/// [`replace`] 没有失败时的结果。
enum Replacement {
    /// 新文件取代了旧文件（或原本不存在文件的位置）。
    Done,
    /// 什么都没改：新文件不会是同一个文件，所以要原地写入。
    InPlace,
}

/// 把 `bytes` 写进 `path` 旁边的新文件并落到磁盘，再改名覆盖 `path`，取代 `existing`
/// 文件（保留其权限与属组）或原本不存在的文件。以下情况返回 `InPlace` 且什么都不改：
/// 新文件不会是同一个文件时（[`Executor::write_file`]），属组或改名被拒绝时，以及新文件的 ACL
/// 或安全标签会不同时（[`takes_access_attributes`]）。新文件无法完整写出时失败，什么都不改。
#[cfg(unix)]
fn replace(path: &Path, existing: Option<&Metadata>, bytes: &[u8]) -> Result<Replacement, String> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid 不接受参数，总是成功，也不访问内存。
    let user = unsafe { libc::geteuid() };
    if existing.is_some_and(|existing| existing.nlink() != 1 || existing.uid() != user) {
        return Ok(Replacement::InPlace);
    }
    let Some(directory) = path.parent() else {
        return Ok(Replacement::InPlace);
    };
    // 用自己的短名字，这样凡是放得下原文件名的地方都放得下它。
    let temporary = directory.join(format!(".zx-agent-write-{}.tmp", uuid::Uuid::new_v4()));
    let file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
    {
        Ok(file) => file,
        // 目录不接受新文件，但文件本身也许仍然可写。
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            return Ok(Replacement::InPlace);
        }
        Err(error) => return Err(nothing_changed(path, &error)),
    };
    let replaced = fill_and_rename(file, &temporary, path, existing, bytes);
    if !matches!(replaced, Ok(Replacement::Done)) {
        // 尽力而为：新文件没有取代旧文件，也没有任何东西引用它。
        let _ = std::fs::remove_file(&temporary);
    }
    replaced
}

/// 在不把新文件改名替换到原位的平台上：所有文件都原地写入。
#[cfg(not(unix))]
fn replace(_path: &Path, _existing: Option<&Metadata>, _bytes: &[u8]) -> Result<Replacement, String> {
    Ok(Replacement::InPlace)
}

/// 给 `temporary` 处的新文件 `file` 设置 `existing` 的权限与属组，检查它的 ACL 与安全标签也相同，把
/// `bytes` 写进去并落到磁盘，再改名覆盖 `path`，如 [`replace`] 所做。
#[cfg(unix)]
fn fill_and_rename(
    mut file: File,
    temporary: &Path,
    path: &Path,
    existing: Option<&Metadata>,
    bytes: &[u8],
) -> Result<Replacement, String> {
    if let Some(existing) = existing
        && !(takes_permissions_and_group(&file, existing) && takes_access_attributes(temporary, path))
    {
        return Ok(Replacement::InPlace);
    }
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| nothing_changed(path, &error))?;
    Ok(match std::fs::rename(temporary, path) {
        Ok(()) => Replacement::Done,
        // 例如单独挂载的文件，什么都无法改名覆盖它。
        Err(_) => Replacement::InPlace,
    })
}

/// 新文件 `file` 现在是否具有 `existing` 的权限与属组。它的属组是所在目录的或本用户的；
/// 其他属组在本用户有权设置时保留。
#[cfg(unix)]
fn takes_permissions_and_group(file: &File, existing: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // 被拒绝只表示新文件会不同：那时文件就原地写入。
    if file.set_permissions(existing.permissions()).is_err() {
        return false;
    }
    match file.metadata() {
        Ok(created) if created.gid() == existing.gid() => true,
        Ok(_) => std::os::unix::fs::fchown(file, None, Some(existing.gid())).is_ok(),
        Err(_) => false,
    }
}

/// 除权限与所有者外，决定谁能对文件做什么的扩展属性：它的 POSIX ACL 与 SELinux 标签。
/// 新文件根据所在目录与系统策略得到自己的一份，把它改名覆盖旧文件会改变这些属性。
#[cfg(target_os = "linux")]
const ACCESS_ATTRIBUTES: [&std::ffi::CStr; 2] = [c"system.posix_acl_access", c"security.selinux"];

/// `temporary` 处的新文件是否具有 `path` 处文件的 [`ACCESS_ATTRIBUTES`]。在设置权限之后检查，
/// 因为设置权限会改变它得到的 ACL 的 mask。
#[cfg(target_os = "linux")]
fn takes_access_attributes(temporary: &Path, path: &Path) -> bool {
    ACCESS_ATTRIBUTES
        .iter()
        .all(|name| attribute(temporary, name) == attribute(path, name))
}

/// 在不以扩展属性读取 ACL 与安全标签的平台上（如 macOS），认为新文件具有与旧文件相同的属性。
#[cfg(all(unix, not(target_os = "linux")))]
fn takes_access_attributes(_temporary: &Path, _path: &Path) -> bool {
    true
}

/// `path` 处文件的扩展属性 `name` 的值；没有该属性或值无法读取时为 `None`。
#[cfg(target_os = "linux")]
fn attribute(path: &Path, name: &std::ffi::CStr) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: 两个字符串都以 NUL 结尾且活过这次调用；大小为零的空缓冲区只查询值的大小，
    // 不会写入任何内容。
    let size = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
    let mut value = vec![0u8; usize::try_from(size).ok()?];
    // SAFETY: 两个字符串都以 NUL 结尾且活过这次调用，`value` 有足够空间容纳调用最多写入的
    // `value.len()` 字节。
    let read = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), value.as_mut_ptr().cast(), value.len()) };
    value.truncate(usize::try_from(read).ok()?);
    Some(value)
}

/// 替换 `path` 时在改动任何东西之前就以 `error` 失败的错误。
#[cfg(unix)]
fn nothing_changed(path: &Path, error: &std::io::Error) -> String {
    format!("cannot write {}: {error}; the file was not changed", path.display())
}

/// 拒绝写入不是普通文件的东西，遇到目录时附上提示。
fn check_regular_file(path: &Path, meta: &std::fs::Metadata) -> Result<(), String> {
    if meta.is_dir() {
        return Err(directory_write_error(path));
    }
    if !meta.is_file() {
        return Err(special_file_error(path));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// 足够让不等待的打开完成；等待另一端的打开永远不会自行结束。
    const PROMPTLY: Duration = Duration::from_secs(5);

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_in_place_of_a_checked_file_is_not_written_and_not_waited_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fifo");
        crate::builtin::test_support::make_fifo(&path);
        let target = path.clone();

        let written = tokio::time::timeout(
            PROMPTLY,
            tokio::task::spawn_blocking(move || overwrite_regular_file(&target, b"x")),
        )
        .await;
        // 打开读端会让正在等待的写端打开结束。
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();

        let refused = written.expect("the write waited for a reader").unwrap();
        assert!(refused.is_err(), "{refused:?}");
    }

    #[tokio::test]
    async fn overwriting_a_file_replaces_its_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "a longer original").unwrap();

        overwrite_regular_file(&path, b"short").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "short");
    }

    #[cfg(unix)]
    mod replacement {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::path::Path;

        use super::super::overwrite_regular_file;

        fn read(path: &Path) -> String {
            std::fs::read_to_string(path).unwrap()
        }

        fn inode(path: &Path) -> u64 {
            std::fs::metadata(path).unwrap().ino()
        }

        fn set_mode(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        #[test]
        fn a_file_is_replaced_whole_by_a_new_one_with_its_permissions_and_group() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("f.txt");
            std::fs::write(&path, "old").unwrap();
            set_mode(&path, 0o640);
            let before = std::fs::metadata(&path).unwrap();

            overwrite_regular_file(&path, b"new").unwrap();

            let after = std::fs::metadata(&path).unwrap();
            assert_eq!(read(&path), "new");
            assert_ne!(after.ino(), before.ino(), "a new file took its place");
            assert_eq!(after.permissions().mode() & 0o7777, 0o640);
            assert_eq!(after.gid(), before.gid());
            // 旁边没有留下任何东西。
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }

        #[test]
        fn a_file_with_another_name_or_behind_a_link_is_written_in_place() {
            let dir = tempfile::tempdir().unwrap();
            let shared = dir.path().join("shared.txt");
            std::fs::write(&shared, "old").unwrap();
            let other_name = dir.path().join("other-name.txt");
            std::fs::hard_link(&shared, &other_name).unwrap();
            let target = dir.path().join("target.txt");
            std::fs::write(&target, "old").unwrap();
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let (shared_inode, target_inode) = (inode(&shared), inode(&target));

            overwrite_regular_file(&other_name, b"through another name").unwrap();
            overwrite_regular_file(&link, b"through a link").unwrap();

            assert_eq!(read(&shared), "through another name");
            assert_eq!(inode(&shared), shared_inode);
            assert_eq!(read(&target), "through a link");
            assert_eq!(inode(&target), target_inode);
            assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        }

        /// 同时允许用户 `uid` 读取的 POSIX ACL，与 `setfacl -m u:<uid>:r` 写出的一样：版本 2，
        /// 然后依次是所有者、该用户、所属组、mask 与其他人的（tag、权限、id）
        /// （linux/posix_acl_xattr.h）。
        #[cfg(target_os = "linux")]
        fn acl_with_reader(uid: u32) -> Vec<u8> {
            const UNDEFINED: u32 = u32::MAX;
            let mut acl = 2u32.to_le_bytes().to_vec();
            for (tag, permissions, id) in [
                (0x01u16, 6u16, UNDEFINED),
                (0x02, 4, uid),
                (0x04, 4, UNDEFINED),
                (0x10, 4, UNDEFINED),
                (0x20, 0, UNDEFINED),
            ] {
                acl.extend(tag.to_le_bytes());
                acl.extend(permissions.to_le_bytes());
                acl.extend(id.to_le_bytes());
            }
            acl
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn a_file_with_an_acl_a_new_file_would_not_have_is_written_in_place() {
            use std::os::unix::ffi::OsStrExt;

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("f.txt");
            std::fs::write(&path, "old").unwrap();
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            let acl = acl_with_reader(65534);
            // SAFETY: 两个字符串都以 NUL 结尾且活过这次调用，`acl` 存有调用读取的 `acl.len()`
            // 字节。
            let set = unsafe {
                libc::setxattr(
                    c_path.as_ptr(),
                    c"system.posix_acl_access".as_ptr(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            };
            if set != 0 {
                // 不支持 ACL 的文件系统：新文件不会丢失任何 ACL。
                eprintln!("skipped: the file system has no ACLs");
                return;
            }
            let before = inode(&path);

            overwrite_regular_file(&path, b"new").unwrap();

            assert_eq!(read(&path), "new");
            assert_eq!(inode(&path), before, "written in place, with its ACL");
        }

        #[test]
        fn a_new_file_is_created_whole_and_a_read_only_one_is_refused_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let new = dir.path().join("new.txt");
            let read_only = dir.path().join("read-only.txt");
            std::fs::write(&read_only, "kept").unwrap();
            set_mode(&read_only, 0o444);

            overwrite_regular_file(&new, b"fresh").unwrap();
            let refused = overwrite_regular_file(&read_only, b"x").unwrap_err();

            assert_eq!(read(&new), "fresh");
            assert!(refused.contains("Permission denied"), "{refused}");
            assert_eq!(read(&read_only), "kept");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        }

        #[test]
        fn a_file_in_a_directory_that_takes_no_new_file_is_written_in_place() {
            let dir = tempfile::tempdir().unwrap();
            let locked = dir.path().join("locked");
            std::fs::create_dir(&locked).unwrap();
            let path = locked.join("f.txt");
            std::fs::write(&path, "old").unwrap();
            let before = inode(&path);
            set_mode(&locked, 0o555);

            let written = overwrite_regular_file(&path, b"new");

            // 恢复可写，以便删除临时目录。
            set_mode(&locked, 0o755);
            written.unwrap();
            assert_eq!(read(&path), "new");
            assert_eq!(inode(&path), before);
        }
    }
}
