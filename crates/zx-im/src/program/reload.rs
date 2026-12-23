//! 程序运行期间重读 im.toml 的名单：收到 SIGHUP 时，只要服务端各段通过启动时的检查，就用其中的
//! `[access]` 替换服务端的名单。等待轮到自己服务的副本也会重读，并按读到的内容服务。
//! 聊天自己的设置保持启动时读到的样子：新名单里不再有的聊天只是不再用到它的设置，
//! 在为主的副本和接手的副本里都是如此。重读不会让一个聊天按与文件所给不同的设置开始服务：
//! 文件新加服务的聊天，若其 `[[chats]]` 条目与生效中的不同，在重启前不进名单。
//! 文件改了已服务聊天的设置时，该聊天继续按生效中的设置服务。日志会指明这两种情况（[`plan`]）。

use std::collections::HashSet;
use std::path::PathBuf;

use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::config_file::{OwnChat, ServerSections, read_file};
use super::log;
use crate::{Access, ChatId, UserId};

/// 启动时确定、每次重读都依据的内容：im.toml 在哪里、服务端运行的 `platforms`，以及 `[[chats]]`
/// 给各聊天的自己的设置，重启前一直生效。
pub(super) struct Started {
    pub(super) path: PathBuf,
    pub(super) platforms: Vec<String>,
    pub(super) chats: Vec<OwnChat>,
}

/// 每次收到 SIGHUP 都重读 `started` 的 im.toml，直到 `cancel`，并把名单交给 `access`，
/// 等待重启的聊天除外（[`plan`]）。本函数返回之前就开始监听信号，这样此后的 SIGHUP 会触发重读，
/// 而不是结束进程。文件读不出，或服务端各段没通过检查时，名单保持不变，日志说明原因。
/// 无法监听信号时，记录下来，不做任何重读，也没有任务。
pub(super) fn on_hangup(started: Started, access: Access, cancel: CancellationToken) -> Option<JoinHandle<()>> {
    match signal(SignalKind::hangup()) {
        Ok(hangups) => Some(tokio::spawn(reload_on(hangups, started, access, cancel))),
        Err(error) => {
            log::failed(&format!(
                "cannot listen for SIGHUP; {} is read again only by a restart: {error}",
                started.path.display()
            ));
            None
        }
    }
}

/// 每收到一次 `hangups` 就重读 `started` 的文件，直到 `cancel`。
async fn reload_on(mut hangups: Signal, started: Started, access: Access, cancel: CancellationToken) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            received = hangups.recv() => {
                if received.is_none() {
                    return;
                }
            }
        }
        // 对文件的一次小而有界的读取，与信号一样少见。
        reload(&started, &access);
    }
}

/// 重读 `started` 的 im.toml，把它规划的名单交给 `access`，否则记录原因；
/// 日志指明每个自己的设置要等重启的聊天。
fn reload(started: &Started, access: &Access) {
    let Started { path, platforms, chats } = started;
    let names: HashSet<&str> = platforms.iter().map(String::as_str).collect();
    match read_file(path).and_then(|file| file.server_sections(&names)) {
        Ok(sections) => {
            let Plan {
                served_chats,
                approvers,
                held_back,
                changed,
            } = plan(|platform, chat| access.serves(platform, chat), chats, sections);
            log::reloaded(served_chats.len(), approvers.len());
            access.replace(served_chats, approvers);
            for (platform, chat) in &held_back {
                log::held_back(platform, chat);
            }
            for (platform, chat) in &changed {
                log::settings_wait(platform, chat);
            }
        }
        Err(error) => log::failed(&format!(
            "cannot reload {}; the lists stay as they were: {error:#}",
            path.display()
        )),
    }
}

/// 一次重读如何处理读到的文件：交给服务端的名单，以及自己的设置要等重启的聊天，后者会告知运维人员。
struct Plan {
    served_chats: Vec<(String, ChatId)>,
    approvers: Vec<(String, UserId)>,
    /// 文件服务、此前未服务、且自己的设置与生效中的不同的聊天：不放进服务的聊天，重启后才服务。
    held_back: Vec<(String, ChatId)>,
    /// 重读前后都服务、文件改了其自己设置的聊天：重启前按生效中的设置服务。
    changed: Vec<(String, ChatId)>,
}

/// 在按 `was_served` 回答、各聊天自己的设置为 `in_effect`（即启动时的设置）的服务端里，重读 `file`
/// 会做什么。
///
/// 不管文件给出什么，服务端都按生效中的设置服务一个聊天。所以文件以不同的自己的设置服务的聊天，
/// 若此前未服务，就不放进名单，等重启后服务；若此前已服务，就继续按生效中的设置服务；
/// 计划会指明这两种情况。文件给该聊天的 `[[chats]]` 条目与启动时读到的相同，
/// 或像启动时一样没有给出时，设置就算相同（[`OwnChat`]）。
fn plan(was_served: impl Fn(&str, &ChatId) -> bool, in_effect: &[OwnChat], file: ServerSections) -> Plan {
    let ServerSections {
        served_chats: listed,
        approvers,
        chats,
        // 属于重启才生效的，与聊天自己的设置一样。
        peers: _,
        daily: _,
        schedules: _,
        sessions: _,
    } = file;
    let mut plan = Plan {
        served_chats: Vec::with_capacity(listed.len()),
        approvers,
        held_back: Vec::new(),
        changed: Vec::new(),
    };
    for (platform, chat) in listed {
        if own(&chats, &platform, &chat) == own(in_effect, &platform, &chat) {
            plan.served_chats.push((platform, chat));
        } else if was_served(&platform, &chat) {
            // 既要指明也要服务：两个名单各一份。
            plan.changed.push((platform.clone(), chat.clone()));
            plan.served_chats.push((platform, chat));
        } else {
            plan.held_back.push((platform, chat));
        }
    }
    plan
}

/// `chats` 给 `platform` 上聊天 `chat` 的自己的设置，如果有的话。
fn own<'a>(chats: &'a [OwnChat], platform: &str, chat: &ChatId) -> Option<&'a OwnChat> {
    chats.iter().find(|own| own.platform == platform && own.chat == *chat)
}

#[cfg(test)]
mod tests {
    use super::super::config_file::ConfigFile;
    use super::*;

    /// slack:C2 自己的 agent 与审批人。
    const PROD: &str = "[[chats]]\nchat = \"slack:C2\"\nagent = \"prod\"\napprovers = [\"slack:U9\"]\n";

    /// 在 slack 上服务 `chats`、由 U1 审批的 im.toml 中服务端的各段，后接 `own`。
    fn file(chats: &[&str], own: &str) -> ServerSections {
        let listed: Vec<String> = chats.iter().map(|chat| format!("\"slack:{chat}\"")).collect();
        let text = format!(
            "[access]\nchats = [{}]\napprovers = [\"slack:U1\"]\n[sessions]\ndir = \"d\"\n{own}",
            listed.join(", ")
        );
        let file = ConfigFile::parse(&text).unwrap();
        file.server_sections(&HashSet::from(["slack"])).unwrap()
    }

    /// 在 slack 上服务 `served`、以 `start` 启动的服务端里，重读 `file` 会做什么。
    fn planned(served: &[&str], start: &ServerSections, file: ServerSections) -> Plan {
        let was_served = |platform: &str, chat: &ChatId| platform == "slack" && served.contains(&chat.0.as_str());
        plan(was_served, &start.chats, file)
    }

    fn slack(chat: &str) -> (String, ChatId) {
        ("slack".into(), ChatId(chat.into()))
    }

    #[test]
    fn a_new_chat_with_settings_of_its_own_is_held_back_and_named() {
        let start = file(&["C1"], "");
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], PROD));
        assert_eq!(plan.served_chats, [slack("C1")]);
        assert_eq!(plan.held_back, [slack("C2")]);
        assert_eq!(plan.changed, []);
    }

    #[test]
    fn a_new_chat_without_settings_of_its_own_is_served() {
        let start = file(&["C1"], "");
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], ""));
        assert_eq!(plan.served_chats, [slack("C1"), slack("C2")]);
        assert_eq!(plan.held_back, []);
        assert_eq!(plan.changed, []);
    }

    #[test]
    fn a_new_chat_with_the_settings_in_effect_is_served() {
        // 被早先的一次重读连同其条目移出名单，现在又带着这个条目回来了。
        let start = file(&["C1", "C2"], PROD);
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], PROD));
        assert_eq!(plan.served_chats, [slack("C1"), slack("C2")]);
        assert_eq!(plan.held_back, []);
        assert_eq!(plan.changed, []);
    }

    #[test]
    fn a_new_chat_without_the_settings_in_effect_for_it_is_held_back_and_named() {
        // 回到名单上，却没有启动时读到的那个条目：否则它会按那个条目服务。
        let start = file(&["C1", "C2"], PROD);
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], ""));
        assert_eq!(plan.served_chats, [slack("C1")]);
        assert_eq!(plan.held_back, [slack("C2")]);
        assert_eq!(plan.changed, []);
    }

    #[test]
    fn a_served_chat_whose_settings_the_file_changes_or_drops_stays_served_and_is_named() {
        let start = file(&["C1", "C2"], PROD);
        for own in [PROD.replace("slack:U9", "slack:U8"), String::new()] {
            let plan = planned(&["C1", "C2"], &start, file(&["C1", "C2"], &own));
            assert_eq!(plan.served_chats, [slack("C1"), slack("C2")], "{own}");
            assert_eq!(plan.held_back, [], "{own}");
            assert_eq!(plan.changed, [slack("C2")], "{own}");
        }
    }

    #[test]
    fn a_served_chat_that_the_file_gives_settings_of_its_own_stays_served_and_is_named() {
        let start = file(&["C1", "C2"], "");
        let plan = planned(&["C1", "C2"], &start, file(&["C1", "C2"], PROD));
        assert_eq!(plan.served_chats, [slack("C1"), slack("C2")]);
        assert_eq!(plan.held_back, []);
        assert_eq!(plan.changed, [slack("C2")]);
    }

    #[test]
    fn a_chat_the_file_no_longer_serves_is_dropped() {
        let start = file(&["C1", "C2"], PROD);
        let plan = planned(&["C1", "C2"], &start, file(&["C1"], ""));
        assert_eq!(plan.served_chats, [slack("C1")]);
        assert_eq!(plan.held_back, []);
        assert_eq!(plan.changed, []);
    }

    #[test]
    fn the_approvers_are_those_of_the_file_whatever_is_held_back() {
        let start = file(&["C1"], "");
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], PROD));
        assert_eq!(plan.approvers, [("slack".to_string(), UserId("U1".into()))]);
    }
}
