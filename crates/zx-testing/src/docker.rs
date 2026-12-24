//! 容器测试用的 Docker：不需要 Docker 就能用的假 `docker` 程序（[`FakeDocker`]），以及对真实 Docker
//! 的测试用的镜像、工作区与查询（[`real_image`]、[`real_workspace`]、[`owner`]、[`lists`]）。

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 把每次调用的参数记录到 `calls/`，并按旁边的文件作答：`run.fail`（docker run 以这条消息失败）、
/// `probe.code` 与 `probe.err`（启动探测失败）、`cmd.out`、`cmd.err`、`cmd.code` 与 `cmd.hang`
/// （命令的结果，或永不结束的命令）、`read.out` 与 `read.code`（读文件）、`write.code` 与 `write.err`
/// （写文件，其输入保存为 `write.in`；有 `write.held` 时先不读输入）。清扫时最近一条命令的客户端
/// （进程号在 `cmd.pid`）还在，就写下 `sweep.early`。
const FAKE_DOCKER: &str = r#"#!/bin/sh
# The readiness check of FakeDocker::install, not recorded as a call.
if [ "$1" = "--zx-ready" ]; then exit 0; fi
dir=$(cd "$(dirname "$0")" && pwd)
call=$(mktemp "$dir/calls/call.XXXXXX")
for arg in "$@"; do printf '%s\0' "$arg" >> "$call"; done
case "$1" in
  run)
    if [ -f "$dir/run.fail" ]; then cat "$dir/run.fail" >&2; exit 125; fi
    echo $$ > "$dir/run.pid"
    exec cat
    ;;
  exec)
    shift
    # Skip the options before the container name: --user, --workdir for commands and
    # --interactive, which takes no value, for writes.
    while [ "${1#--}" != "$1" ]; do
      if [ "$1" = --interactive ]; then shift; else shift 2; fi
    done
    shift 4
    label=$1
    case "$label" in
      zx-agent-probe)
        # Like Docker, exec fails until the container runs.
        if [ ! -f "$dir/run.pid" ]; then echo "container is not running" >&2; exit 1; fi
        if [ -f "$dir/probe.code" ]; then cat "$dir/probe.err" >&2; exit "$(cat "$dir/probe.code")"; fi
        printf 'arch=x86_64\nkernel=6.0.0-fake\n--- os-release\nPRETTY_NAME="Fake Linux 1"\n'
        exit 0 ;;
      zx-agent-run)
        echo $$ > "$dir/cmd.pid"
        if [ -f "$dir/cmd.hang" ]; then exec sleep 30; fi
        if [ -f "$dir/cmd.out" ]; then cat "$dir/cmd.out"; fi
        if [ -f "$dir/cmd.err" ]; then cat "$dir/cmd.err" >&2; fi
        exit "$(cat "$dir/cmd.code" 2>/dev/null || echo 0)" ;;
      zx-agent-read)
        if [ -f "$dir/read.out" ]; then cat "$dir/read.out"; fi
        exit "$(cat "$dir/read.code" 2>/dev/null || echo 0)" ;;
      zx-agent-write)
        while [ -f "$dir/write.held" ]; do sleep 0.01; done
        cat > "$dir/write.in"
        if [ -f "$dir/write.err" ]; then cat "$dir/write.err" >&2; fi
        exit "$(cat "$dir/write.code" 2>/dev/null || echo 0)" ;;
      zx-agent-sweep)
        if kill -0 "$(cat "$dir/cmd.pid" 2>/dev/null)" 2>/dev/null; then : > "$dir/sweep.early"; fi
        if [ -f "$dir/sweep.slow" ]; then sleep 1; fi
        exit 0 ;;
    esac
    echo "fake docker: unexpected exec $label" >&2
    exit 2 ;;
esac
echo "fake docker: unexpected $1" >&2
exit 2
"#;

/// 假的 `docker` 程序，连同一个挂载用的工作区。
pub struct FakeDocker {
    dir: tempfile::TempDir,
    workspace: tempfile::TempDir,
}

/// 运行刚写好的脚本，直到它启动。一个测试线程在另一个线程写脚本时 fork，
/// 会让子进程得到写描述符的副本；在该子进程执行自己的程序之前，运行脚本会以 ETXTBSY 失败。
/// 脚本一旦启动，就不再有任何地方以写方式打开它的描述符。没有可以等待的事件，所以短暂停顿后重试检查。
fn wait_until_runnable(program: &Path) {
    const ATTEMPTS: u32 = 200;
    for _ in 0..ATTEMPTS {
        match std::process::Command::new(program).arg("--zx-ready").status() {
            Ok(status) => {
                assert!(status.success(), "{} --zx-ready: {status}", program.display());
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("cannot run {}: {error}", program.display()),
        }
    }
    panic!("{} stayed busy for {ATTEMPTS} attempts", program.display());
}

impl FakeDocker {
    /// 写好程序并等到它能运行。
    pub fn install() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("calls")).unwrap();
        let program = dir.path().join("docker");
        std::fs::write(&program, FAKE_DOCKER).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        wait_until_runnable(&program);
        Self {
            dir,
            workspace: tempfile::tempdir().unwrap(),
        }
    }

    /// 程序 `docker` 与它的文件所在的目录；放在 PATH 最前面就代替了真实的 docker。
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// 挂载到容器里的工作区。
    pub fn workspace(&self) -> PathBuf {
        self.workspace.path().canonicalize().unwrap()
    }

    /// 写下程序照着作答的文件 `file`。
    pub fn answer(&self, file: &str, text: &str) {
        std::fs::write(self.dir.path().join(file), text).unwrap();
    }

    /// 到目前为止的每次调用，以其参数表示。
    pub fn calls(&self) -> Vec<Vec<String>> {
        std::fs::read_dir(self.dir.path().join("calls"))
            .unwrap()
            .map(|entry| {
                let bytes = std::fs::read(entry.unwrap().path()).unwrap();
                String::from_utf8(bytes)
                    .unwrap()
                    .split_terminator('\0')
                    .map(String::from)
                    .collect()
            })
            .collect()
    }

    /// 对标签为 `label` 的脚本调用 `docker exec` 的各次记录。
    pub fn execs(&self, label: &str) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|call| call.first().map(String::as_str) == Some("exec") && call.iter().any(|arg| arg == label))
            .collect()
    }
}

/// exec 调用中 `label` 之后的参数。
pub fn after<'a>(call: &'a [String], label: &str) -> &'a [String] {
    let position = call.iter().position(|arg| arg == label).unwrap();
    &call[position + 1..]
}

/// 真实 Docker 测试用的镜像；为 None 时跳过这些测试。
pub fn real_image() -> Option<String> {
    let image = std::env::var("ZX_DOCKER_TEST_IMAGE")
        .ok()
        .filter(|image| !image.is_empty());
    if image.is_none() {
        eprintln!("skipped: set ZX_DOCKER_TEST_IMAGE to a local image with bash to run this test against Docker");
    }
    image
}

/// 其他用户可读的临时工作区，就像通常的检出目录。在原生 Linux 上，容器的默认用户不拥有它，而
/// tempfile 以 0700 模式创建目录。
pub fn real_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

/// 拥有 `workspace` 的用户（它由测试进程创建）：即 agent 自己的用户。
pub fn owner(workspace: &Path) -> u32 {
    std::fs::metadata(workspace).unwrap().uid()
}

/// `docker ps` 是否列出 `filter` 选中的容器（无论是否在运行）。
pub fn lists(filter: &str) -> bool {
    let output = std::process::Command::new("docker")
        .args(["ps", "--all", "--quiet", "--filter", filter])
        .output()
        .unwrap();
    !output.stdout.is_empty()
}
