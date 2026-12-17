//! 系统提示词的 `environment` 段落里关于命令在哪里运行的说明。
//!
//! 模型需要的事实（例如操作系统与日期）在打开会话时写进提示词，而不是留给模型自己去发现：
//! 发现它们要花工具调用，而且策略可能拒绝或询问那些能揭示它们的命令。[`machine_section`] 为
//! [`LocalExecutor`] 描述本机；容器用同样的标签、时间与操作系统名称描述自己（[`current_time`]、
//! [`pretty_name`]）。
//!
//! [`LocalExecutor`]: super::LocalExecutor

use std::path::Path;

use crate::builtin::calendar::civil_from_days;
use crate::builtin::time::now_ms;

/// 说明命令运行在什么系统上的那一行的标签。
pub(super) const OS_LABEL: &str = "OS: ";
/// 说明段落生成时间的那一行的标签。
pub(super) const OPENED_LABEL: &str = "Session opened: ";
/// 写出工作目录的那一行的标签。
pub(super) const WORKING_DIRECTORY_LABEL: &str = "Working directory: ";

/// 关于本机的事实；Claude Code、Codex 与 Gemini CLI 也给模型类似的信息。主机名与用户名不写，
/// 因为提示词会发给第三方模型。
///
/// 段落在打开会话时生成，并注明这一点：一直开着的会话（如聊天）中的运行会在之后才发生。
/// 时间是提示词的一部分，所以恢复的会话会得到新的提示词前缀，第一次请求时不会命中 provider
/// 的提示词缓存。
pub(super) fn machine_section(cwd: &Path) -> String {
    let os = format!("{} ({})", os_release(), std::env::consts::ARCH);
    format!(
        "{OS_LABEL}{os}\n{OPENED_LABEL}{}\n{WORKING_DIRECTORY_LABEL}{}",
        current_time(),
        cwd.display()
    )
}

/// 当前的 UTC 时间，已知时附上本机的时区，按 environment 段落的写法。
pub(super) fn current_time() -> String {
    let utc = format_utc(now_ms() / 1000);
    match time_zone() {
        Some(zone) => format!("{utc} (local time zone: {zone})"),
        None => utc,
    }
}

/// 操作系统的名称与版本，从文件读取，不运行命令。文件不存在或不可读时退回到目标平台的操作系统名。
fn os_release() -> String {
    // 读取错误只会让描述不那么具体，所以丢弃。
    let release = match std::env::consts::OS {
        "linux" => std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| pretty_name(&text))
            .map(|name| {
                let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
                match kernel {
                    Some(kernel) => format!("{name}, Linux kernel {}", kernel.trim()),
                    None => name,
                }
            }),
        "macos" => std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist")
            .ok()
            .and_then(|plist| {
                Some(format!(
                    "{} {}",
                    plist_string(&plist, "ProductName")?,
                    plist_string(&plist, "ProductVersion")?
                ))
            }),
        _ => None,
    };
    release.unwrap_or_else(|| std::env::consts::OS.to_string())
}

/// os-release 文件中的 `PRETTY_NAME`，例如 `Ubuntu 24.04.1 LTS`。
pub(super) fn pretty_name(os_release: &str) -> Option<String> {
    let value = os_release.lines().find_map(|line| line.strip_prefix("PRETTY_NAME="))?;
    Some(value.trim().trim_matches('"').to_string())
}

/// XML property list 中 `key` 的字符串值。
fn plist_string<'a>(plist: &'a str, key: &str) -> Option<&'a str> {
    let (_, after_key) = plist.split_once(&format!("<key>{key}</key>"))?;
    let (_, after_open) = after_key.split_once("<string>")?;
    let (value, _) = after_open.split_once("</string>")?;
    Some(value.trim())
}

/// IANA 时区名，例如 `Asia/Shanghai`，取自 `TZ` 或 `/etc/localtime` 链接。
fn time_zone() -> Option<String> {
    // `TZ` 未设置或不是 Unicode 时，退回到下面的系统设置。
    let from_env = std::env::var("TZ").ok().filter(|zone| !zone.trim().is_empty());
    if let Some(zone) = from_env {
        return Some(zone.trim_start_matches(':').to_string());
    }
    // 没有链接（或不是链接）表示时区未知；提示词中就不写时区。
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let target = target.to_string_lossy();
    let (_, zone) = target.split_once("zoneinfo/")?;
    Some(zone.to_string())
}

/// 把自 Unix 纪元以来的秒数写成 `YYYY-MM-DD HH:MM UTC`。
fn format_utc(secs: u64) -> String {
    let (hour, minute) = (secs % 86_400 / 3600, secs % 3600 / 60);
    let (year, month, day) = civil_from_days(secs / 86_400);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_times_including_leap_days() {
        assert_eq!(format_utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_utc(951_782_400), "2000-02-29 00:00 UTC");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14 22:13 UTC");
    }

    #[test]
    fn environment_names_the_os_the_time_the_session_was_opened_and_the_directory() {
        let section = machine_section(Path::new("/srv/app"));
        let lines: Vec<&str> = section.lines().collect();
        assert_eq!(lines.len(), 3, "{section}");
        assert!(lines[0].starts_with("OS: "), "{section}");
        assert!(
            lines[1].starts_with("Session opened: ") && lines[1].contains(" UTC"),
            "{section}"
        );
        assert_eq!(lines[2], "Working directory: /srv/app");
    }

    #[test]
    fn reads_os_names_from_release_files() {
        let os_release = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nID=ubuntu\n";
        assert_eq!(pretty_name(os_release).as_deref(), Some("Ubuntu 24.04.1 LTS"));
        let plist = "<dict>\n\t<key>ProductName</key>\n\t<string>macOS</string>\n\t<key>ProductVersion</key>\n\t<string>15.5</string>\n</dict>";
        assert_eq!(plist_string(plist, "ProductVersion"), Some("15.5"));
    }
}
