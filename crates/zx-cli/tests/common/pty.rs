//! 伪终端，供给程序一个终端的 `chat` 与 `run` 测试使用。
//! 只由它们声明（`#[path = "common/pty.rs"]`），这样其他测试二进制不会编译它而不用。

use std::os::fd::{FromRawFd, OwnedFd};

/// 新的伪终端：master 端给测试，slave 端交给子进程作为它的终端（stdin 或 stdout）。
pub(crate) fn open() -> (tokio::fs::File, OwnedFd) {
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: 两个输出指针都指向已初始化的局部整数，可选的 name/termios/winsize
    // 指针为空表示使用操作系统默认值。成功时得到两个新的 FD。
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: openpty 已成功；从这里起每个描述符恰好有一个所有者。
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    (tokio::fs::File::from_std(std::fs::File::from(master)), slave)
}
