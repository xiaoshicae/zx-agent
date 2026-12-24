//! 测试运行的程序，例如编译出的 `zx-agent` 或 `zx-im`：在开发者环境之外启动它的命令、测试给它的
//! zx-agent 主目录，以及它留下了什么。Cargo 只把程序的路径交给它所在包的测试
//! （`env!("CARGO_BIN_EXE_<name>")`），所以由测试传入；
//! 工作区里每个程序的测试都以同样的方式启动各自的程序。

use std::path::{Path, PathBuf};
use std::time::Duration;

/// 测试运行的程序一个都不继承的几组变量：zx-agent 自己的，以及 OpenTelemetry 导出器的（SDK
/// 读取的这类变量比程序列出的多）。
const WITHHELD_PREFIXES: [&str; 2] = ["ZX_", "OTEL_"];

/// 程序会读、测试运行的程序不继承的其他变量：两个 provider 的 API key 默认变量，
/// 以及调用方传入的追踪上下文。
const WITHHELD: [&str; 4] = ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "TRACEPARENT", "TRACESTATE"];

/// `program`，为测试构建的二进制，在 `cwd` 中以 zx-agent 主目录 `home` 启动，测试丢弃它时将其杀掉。
/// 调用方补上参数、模型的地址与 key。
///
/// 它不继承开发者环境中任何程序会读的变量：不继承 zx-agent 自己的（`ZX_…`）、provider 的默认 key
/// 变量，也不继承追踪导出的变量（`OTEL_…`、`TRACEPARENT`、`TRACESTATE`）；它只在 `home` 里找配置。
/// 开发者的 `config.toml`、agent、key 与追踪收集器都不会影响测试。
pub fn command(program: &Path, cwd: &Path, home: Home<'_>) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command.current_dir(cwd).kill_on_drop(true);
    for name in WITHHELD {
        command.env_remove(name);
    }
    for (name, _) in std::env::vars_os() {
        if name
            .to_str()
            .is_some_and(|name| WITHHELD_PREFIXES.iter().any(|prefix| name.starts_with(prefix)))
        {
            command.env_remove(name);
        }
    }
    match home {
        Home::Agent(dir) => command.env("ZX_AGENT_HOME", dir),
        Home::User(dir) => command.env("HOME", dir),
    };
    command
}

/// 测试运行的程序在哪里找它的 zx-agent 主目录。
#[derive(Clone, Copy)]
pub enum Home<'a> {
    /// `ZX_AGENT_HOME` 指向这个目录，例如一个 [`AgentHome`]。
    Agent(&'a Path),
    /// `HOME` 是这个目录且未设置 `ZX_AGENT_HOME`：zx-agent 主目录是其中的 `.zx-agent`，chat 与 acp
    /// 默认把会话保存在那里。
    User(&'a Path),
}

/// 对接假模型的测试所用的 config.toml：`top` 放在 `[provider]` 表之前，API key 放在变量 `key_env`
/// 里，不重试，`rest` 放在这些 provider 键之后（更多的键或其他表）。模型的地址放在 `ZX_BASE_URL`
/// 里。
pub fn fake_model_config(key_env: &str, top: &str, rest: &str) -> String {
    retrying_fake_model_config(key_env, 0, top, rest)
}

/// [`fake_model_config`]，对可能重试成功的失败重试 `retries` 次。
pub fn retrying_fake_model_config(key_env: &str, retries: u32, top: &str, rest: &str) -> String {
    format!("{top}\n[provider]\napiKey = \"${{{key_env}}}\"\nmaxRetries = {retries}\n{rest}\n")
}

/// 一个独立的 zx-agent 主目录，供 `ZX_AGENT_HOME` 使用：一个 `config.toml` 与用户的
/// agent（替换内置的 agent）。丢弃时删除。
pub struct AgentHome {
    dir: tempfile::TempDir,
}

impl AgentHome {
    /// `config.toml` 内容为 `config` 的主目录。
    pub fn new(config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), config);
        Self { dir }
    }

    /// 一个没有 `config.toml` 的主目录，其中的 `agents/<builtin>.md` 用 `front` 扩展同名的内置
    /// agent；见 [`write_agent`]。
    pub fn agent(builtin: &str, front: &str) -> Self {
        Self::new("").with_agent(builtin, front)
    }

    /// 本主目录，加上按 [`write_agent`] 写出的 `agents/<builtin>.md`。
    pub fn with_agent(self, builtin: &str, front: &str) -> Self {
        write_agent(self.path(), builtin, front);
        self
    }

    /// 这个目录，以 `ZX_AGENT_HOME` 接受的形式给出。
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// 把 `config` 写成 zx-agent 主目录 `home` 的 `config.toml`，例如设置了 `HOME` 的测试中的
/// `<HOME>/.zx-agent`。
pub fn write_config(home: &Path, config: &str) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(home.join("config.toml"), config).unwrap();
}

/// 在 zx-agent 主目录 `home` 中写入 `agents/<builtin>.md`：一个用 `front`（其 front matter
/// 的其余部分）扩展同名内置 agent 并保留其指令的 agent。命令行不接受的设置，例如权限、
/// 上下文文件或摘要，就以这种方式传给程序。
pub fn write_agent(home: &Path, builtin: &str, front: &str) {
    write_agent_file(
        home,
        builtin,
        &agent_text(&format!("extends = \"{builtin}\"\n{front}"), ""),
    );
}

/// 把 `text` 写成 zx-agent 主目录 `home` 中的 `agents/<name>.md`，并返回其路径。
pub fn write_agent_file(home: &Path, name: &str, text: &str) -> PathBuf {
    let agents = home.join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    let path = agents.join(format!("{name}.md"));
    std::fs::write(&path, text).unwrap();
    path
}

/// front matter 为 `front`、指令为 `body` 的 agent 文件的文本。
pub fn agent_text(front: &str, body: &str) -> String {
    format!("+++\n{front}\n+++\n{body}")
}

/// chat 与 acp 默认在 `home` 下保存 `cwd` 的会话的位置，按 pi 的写法拼出。
pub fn session_dir(home: &Path, cwd: &Path) -> PathBuf {
    let encoded = cwd.display().to_string().trim_start_matches('/').replace('/', "-");
    home.join(".zx-agent/sessions").join(format!("--{encoded}--"))
}

/// 在 `dir` 中写一个会话文件：会话 `id`，在 `cwd` 中开始，有一条提示词，最后写入于 `at_ms`。
/// 测试用这种方式得到一个已知年龄的会话，不受时钟影响，程序会把它当作自己的会话读取。
pub fn write_session_file(dir: &Path, id: &str, cwd: &Path, at_ms: u64, prompt: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let header = serde_json::json!({"type": "session", "version": zx_core::transcript::TRANSCRIPT_VERSION, "id": id,
        "timestamp": at_ms - 1, "cwd": cwd.display().to_string()});
    let message = serde_json::json!({"type": "message", "id": format!("{id}-1"), "parentId": null,
        "timestamp": at_ms, "message": {"role": "user", "content": prompt, "timestamp": at_ms}});
    let path = dir.join(format!("{id}.jsonl"));
    std::fs::write(&path, format!("{header}\n{message}\n")).unwrap();
    path
}

/// `dir` 中的会话文件，按名字排列；目录不存在时为空。
pub fn session_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = read_dir
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "jsonl"))
        .collect();
    files.sort();
    files
}

/// 测试等待自己启动的程序结束的时长：足够慢速机器与容器启动，这样只有挂住的程序才会让测试失败。
const EXIT_WAIT: Duration = Duration::from_secs(60);

/// `ending` 等到的程序的结局。程序在 [`EXIT_WAIT`] 内没有结束时 panic。
async fn in_time<T>(ending: impl Future<Output = std::io::Result<T>>) -> T {
    tokio::time::timeout(EXIT_WAIT, ending)
        .await
        .expect("the program did not end in time")
        .unwrap()
}

/// `child` 是如何结束的。一分钟内没有结束时 panic。
pub async fn ended(child: &mut tokio::process::Child) -> std::process::ExitStatus {
    in_time(child.wait()).await
}

/// `child` 结束后，它写出的内容。一分钟内没有结束时 panic。
pub async fn ended_output(child: tokio::process::Child) -> std::process::Output {
    in_time(child.wait_with_output()).await
}

/// `command` 运行到结束时写出的内容。一分钟内没有结束时 panic。
pub async fn output(mut command: tokio::process::Command) -> std::process::Output {
    in_time(command.output()).await
}

/// 已结束的程序写到 stdout 的内容，有损解码。
pub fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// 已结束的程序写到 stderr 的内容，有损解码。
pub fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// 向 `child` 发送信号 `name`，写法与 `kill` 接受的一样，例如 `-TERM`。
#[cfg(unix)]
pub async fn signal(child: &tokio::process::Child, name: &str) {
    assert!(
        tokio::process::Command::new("kill")
            .args([name, &child.id().unwrap().to_string()])
            .status()
            .await
            .unwrap()
            .success()
    );
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    #[test]
    fn a_program_inherits_no_setting_key_or_trace_export_of_the_developer() {
        let here = Path::new(".");
        let command = command(Path::new("true"), here, Home::User(here));
        let removed: Vec<OsString> = command
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_os_string())
            .collect();
        for name in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "TRACEPARENT", "TRACESTATE"] {
            assert!(removed.contains(&OsString::from(name)), "{name}: {removed:?}");
        }
        // 本进程中存在的 zx-agent 与追踪导出器的变量。
        for (name, _) in std::env::vars_os() {
            if name
                .to_str()
                .is_some_and(|name| name.starts_with("ZX_") || name.starts_with("OTEL_"))
            {
                assert!(removed.contains(&name), "{name:?}: {removed:?}");
            }
        }
    }
}
