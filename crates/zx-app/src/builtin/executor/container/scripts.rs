//! 在容器里运行的 shell 脚本，以及它们回应的退出码。探测自己的退出码表示容器无法使用；
//! 遇到其他失败时会再次探测。

/// 命令会以 root 运行时探测的退出码。
pub(super) const PROBE_ROOT: i32 = 90;
/// 镜像缺少命令所需的程序时探测的退出码。
pub(super) const PROBE_MISSING: i32 = 91;
/// 命令用户无法读取并进入工作区时探测的退出码。
pub(super) const PROBE_NO_WORKSPACE: i32 = 93;
/// 命令用户无法写入以可写方式挂载的工作区时探测的退出码。
pub(super) const PROBE_READ_ONLY_WORKSPACE: i32 = 98;

/// 工作区以只读方式挂载时探测的第三个参数；其他值都表示可写。
pub(super) const PROBE_READ_ONLY: &str = "ro";

/// 检查命令以非 root 用户运行、镜像具备必需的程序、
/// 该用户能读取工作区并在工作区以可写方式挂载时能写入；打印一行系统说明，系统名只取自 os-release。
/// 参数：运行命令所用的 shell、工作区，以及 `rw` 或 `ro`。
pub(super) const PROBE: &str = r#"shell=$1 workspace=$2 access=$3
uid=
while read -r key value rest; do
  [ "$key" = "Uid:" ] && uid=$value
done < /proc/self/status
[ -n "$uid" ] && [ "$uid" != 0 ] || { echo "commands must not run as root (uid ${uid:-unknown})" >&2; exit 90; }
missing=
for program in "$shell" cat head uname mkdir; do
  command -v "$program" >/dev/null 2>&1 || missing="$missing $program"
done
[ -z "$missing" ] || { echo "the image lacks:$missing" >&2; exit 91; }
{ [ -r "$workspace" ] && [ -x "$workspace" ]; } || exit 93
[ "$access" = ro ] || [ -w "$workspace" ] || exit 98
name=$(unset PRETTY_NAME; . /etc/os-release 2>/dev/null; echo "$PRETTY_NAME")
echo "${name:-Linux}, Linux kernel $(uname -r) ($(uname -m))"
exit 0"#;

/// 变成那个 shell。参数：shell 与命令。
pub(super) const RUN: &str = r#"exec "$1" -c "$2""#;

/// 杀死运行它的用户的所有进程，它自己除外（kill(2) 的 pid 为 -1）。以命令用户身份运行时，
/// 这会停止一条命令的整棵进程树，包括在另一个会话中的子进程。`-s KILL -- -1` 是 Debian 的 dash
/// 接受的写法。
pub(super) const SWEEP: &str = r#"kill -s KILL -- -1 2>/dev/null
exit 0"#;

/// 读脚本与写脚本遇到目录时的退出码。
pub(super) const EXIT_DIRECTORY: i32 = 94;
/// 读脚本遇到文件不存在时的退出码。
pub(super) const EXIT_MISSING: i32 = 95;
/// 读脚本与写脚本遇到特殊文件时的退出码。
pub(super) const EXIT_SPECIAL: i32 = 96;
/// 读脚本遇到命令用户无权读取的文件时的退出码。
pub(super) const EXIT_DENIED: i32 = 97;
/// 写脚本无法创建缺少的上级目录时的退出码。
pub(super) const EXIT_NO_DIRECTORY: i32 = 99;
/// 写脚本收到的字节少于发送的字节（例如传送被中断）时的退出码；文件保持原样。
pub(super) const EXIT_INCOMPLETE: i32 = 92;

/// 拒绝目录与特殊文件，创建缺少的上级目录，然后用标准输入替换文件的内容，做法与 `LocalExecutor`
/// 相同：经由旁边的一个新文件，所有字节到齐后改名替换到原位，并保留旧文件的权限（`cp -p`）。
/// 以下情况原地写入：新文件不会是同一个文件时（链接；本用户不能写、有多个名字、
/// 或属于别的所有者或属组的文件；会把自己的属组赋给新文件或不接受新文件的目录），缺少所需的程序时，
/// 以及改名被拒绝时。参数：绝对路径与发送的字节数。
pub(super) const WRITE: &str = r#"case $1 in */?*) dir=${1%/*}; [ -z "$dir" ] || [ -d "$dir" ] || mkdir -p -- "$dir" || exit 99 ;; esac
if [ -d "$1" ]; then exit 94; fi
if [ -e "$1" ] && [ ! -f "$1" ]; then exit 96; fi
case $1 in */*) dir=${1%/*}; [ -n "$dir" ] || dir=/ ;; *) dir=. ;; esac
replace=yes
for program in cp mv rm wc find id; do command -v "$program" >/dev/null 2>&1 || replace=; done
if [ -L "$1" ] || [ -g "$dir" ] || [ ! -w "$dir" ]; then replace=; fi
if [ -n "$replace" ] && [ -e "$1" ] && { [ ! -w "$1" ] || [ -z "$(find "$1" -prune -links 1 -user "$(id -u)" -group "$(id -g)" 2>/dev/null)" ]; }; then replace=; fi
[ -n "$replace" ] || exec cat > "$1"
tmp=$dir/.zx-agent-write-$$.tmp
rm -f -- "$tmp"
fail() { status=$?; rm -f -- "$tmp"; exit "$status"; }
if [ -e "$1" ]; then cp -p -- "$1" "$tmp" || fail; fi
cat > "$tmp" || fail
size=$(wc -c < "$tmp") || fail
[ $size -eq "$2" ] 2>/dev/null || { rm -f -- "$tmp"; exit 92; }
mv -f -- "$tmp" "$1" && exit 0
cat -- "$tmp" > "$1"
status=$?
rm -f -- "$tmp"
exit "$status""#;

/// 拒绝目录、不存在的文件、特殊文件与不可读的文件；然后读取有界的前缀。参数：路径与字节上限。
pub(super) const READ: &str = r#"if [ -d "$1" ]; then exit 94; fi
if [ ! -e "$1" ]; then exit 95; fi
if [ ! -f "$1" ]; then exit 96; fi
if [ ! -r "$1" ]; then exit 97; fi
exec head -c "$2" -- "$1""#;

#[cfg(test)]
mod tests {
    use super::*;

    /// `script` 退出时可能返回的非 0 退出码。
    fn exit_codes(script: &str) -> Vec<i32> {
        let words: Vec<&str> = script
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        let mut codes: Vec<i32> = words
            .windows(2)
            .filter(|pair| pair[0] == "exit")
            .filter_map(|pair| pair[1].parse().ok())
            .filter(|code| *code != 0)
            .collect();
        codes.sort_unstable();
        codes
    }

    #[test]
    fn the_scripts_exit_with_the_codes_the_executor_reads() {
        for (script, mut codes) in [
            (
                PROBE,
                vec![PROBE_ROOT, PROBE_MISSING, PROBE_NO_WORKSPACE, PROBE_READ_ONLY_WORKSPACE],
            ),
            (
                WRITE,
                vec![EXIT_NO_DIRECTORY, EXIT_DIRECTORY, EXIT_SPECIAL, EXIT_INCOMPLETE],
            ),
            (READ, vec![EXIT_DIRECTORY, EXIT_MISSING, EXIT_SPECIAL, EXIT_DENIED]),
        ] {
            codes.sort_unstable();
            assert_eq!(exit_codes(script), codes, "{script}");
        }
    }

    #[test]
    fn the_probe_tells_a_read_only_workspace_by_its_argument() {
        assert!(
            PROBE.contains(&format!("[ \"$access\" = {PROBE_READ_ONLY} ]")),
            "{PROBE}"
        );
    }

    /// 用本机的 `sh` 运行探测，它读的两个系统文件换成测试写的。
    #[cfg(unix)]
    mod probe {
        use std::process::Command;

        use super::super::PROBE;

        /// 镜像的 os-release 内容为 `os_release`（`None` 是没有这个文件）时，探测打印的系统名。
        /// 镜像自己的环境变量里也有一个 `PRETTY_NAME`。
        fn system_name(os_release: Option<&str>) -> String {
            let dir = tempfile::tempdir().unwrap();
            let status = dir.path().join("status");
            std::fs::write(&status, "Name:\tsh\nUid:\t1000\t1000\t1000\t1000\n").unwrap();
            let release = dir.path().join("os-release");
            if let Some(text) = os_release {
                std::fs::write(&release, text).unwrap();
            }
            let script = PROBE
                .replace("/proc/self/status", status.to_str().unwrap())
                .replace("/etc/os-release", release.to_str().unwrap());
            let output = Command::new("sh")
                .args(["-c", &script, "zx-agent-probe", "sh"])
                .arg(dir.path())
                .arg("rw")
                .env("PRETTY_NAME", "from the environment")
                .output()
                .unwrap();
            let printed = String::from_utf8(output.stdout).unwrap();
            let (name, _) = printed.split_once(", Linux kernel ").unwrap();
            name.to_string()
        }

        #[test]
        fn a_system_has_the_name_its_os_release_gives_it() {
            let debian = "ID=debian\nPRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\n";
            assert_eq!(system_name(Some(debian)), "Debian GNU/Linux 12 (bookworm)");
            assert_eq!(system_name(Some("ID=unnamed\n")), "Linux");
            assert_eq!(system_name(None), "Linux");
        }
    }

    /// 用本机的 `sh` 运行写脚本，与容器里的运行方式相同：它做的事都是普通的 POSIX。
    #[cfg(unix)]
    mod write {
        use std::io::Write;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::path::Path;
        use std::process::{Command, Stdio};

        use super::super::{EXIT_INCOMPLETE, WRITE};

        /// 对 `path` 运行写脚本，把 `contents` 作为输入，并告诉它发送了 `sent` 字节。
        /// 返回它的退出码。
        fn write(path: &Path, contents: &[u8], sent: usize) -> Option<i32> {
            let mut child = Command::new("sh")
                .args(["-c", WRITE, "zx-agent-write"])
                .arg(path)
                .arg(sent.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(contents).unwrap();
            child.wait().unwrap().code()
        }

        fn names(dir: &Path) -> usize {
            std::fs::read_dir(dir).unwrap().count()
        }

        #[test]
        fn a_file_is_replaced_by_a_new_one_once_every_byte_has_arrived() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("app.conf");
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            let inode = std::fs::metadata(&path).unwrap().ino();

            assert_eq!(write(&path, b"port = 8080\n", 12), Some(0));

            let after = std::fs::metadata(&path).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "port = 8080\n");
            assert_ne!(after.ino(), inode, "a new file took its place");
            assert_eq!(after.permissions().mode() & 0o7777, 0o640);
            assert_eq!(names(dir.path()), 1);
            // 新文件也以同样的方式整体写成。
            let new = dir.path().join("deep/new.txt");
            assert_eq!(write(&new, b"fresh", 5), Some(0));
            assert_eq!(std::fs::read_to_string(&new).unwrap(), "fresh");
        }

        #[test]
        fn a_transfer_cut_short_leaves_the_file_as_it_was() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("app.conf");
            std::fs::write(&path, "old").unwrap();

            assert_eq!(write(&path, b"port", 12), Some(EXIT_INCOMPLETE));

            assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
            assert_eq!(names(dir.path()), 1);
        }

        #[test]
        fn a_file_with_another_name_is_written_in_place() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("app.conf");
            std::fs::write(&path, "old").unwrap();
            std::fs::hard_link(&path, dir.path().join("other-name")).unwrap();
            let inode = std::fs::metadata(&path).unwrap().ino();

            assert_eq!(write(&path, b"new", 3), Some(0));

            assert_eq!(std::fs::read_to_string(dir.path().join("other-name")).unwrap(), "new");
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        }
    }
}
