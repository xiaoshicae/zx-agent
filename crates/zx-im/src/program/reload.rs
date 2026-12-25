//! 程序运行期间重读 im.toml 的名单：收到 SIGHUP 时，只要服务端各段通过启动时的检查，就用其中的
//! `[access]` 替换服务端的名单。等待轮到自己服务的副本也会重读，并按读到的内容服务。
//! 聊天自己的设置保持启动时读到的样子：新名单里不再有的聊天只是不再用到它的设置，
//! 在为主的副本和接手的副本里都是如此。重读不会让一个聊天按与文件所给不同的设置开始服务：
//! 文件新加服务的聊天，若其 `[[chats]]` 条目与生效中的不同，在重启前不进名单。
//! 文件改了已服务聊天的设置时，该聊天继续按生效中的设置服务。日志会指明这两种情况（[`plan`]）。

use std::path::PathBuf;

use tokio::signal::unix::{SignalKind, signal};

use super::config_file::{OwnChat, ServerSections, read_file};
use super::log;
use crate::{Access, ChatId, UserId};

/// 重读 im.toml 所依据的东西。
pub(super) struct Reload {
    pub(super) im_toml: PathBuf,
    /// 启动时 `[[chats]]` 给各聊天的自己的设置，重启前一直生效：重读的文件与它比较（[`plan`]）。
    pub(super) own_chats: Vec<OwnChat>,
    /// 服务端的名单，由重读到的替换。
    pub(super) access: Access,
}

impl Reload {
    /// 每次收到 SIGHUP 都重读。调用时就开始监听信号，不等返回的 future 第一次被轮询，
    /// 这样此后的 SIGHUP 会触发重读，而不是结束进程。无法监听时记录下来，不做任何重读。
    pub(super) fn on_hangup(self) -> impl Future<Output = ()> + Send {
        let hangups = signal(SignalKind::hangup());
        async move {
            let mut hangups = match hangups {
                Ok(hangups) => hangups,
                Err(error) => {
                    return log::failed(&format!(
                        "cannot listen for SIGHUP; {} is read again only by a restart: {error}",
                        self.im_toml.display()
                    ));
                }
            };
            while hangups.recv().await.is_some() {
                // 对文件的一次小而有界的读取，与信号一样少见。
                self.read_again();
            }
        }
    }

    /// 重读 im.toml，把它规划的名单交给服务端（[`plan`]）；文件读不出，或服务端各段没通过检查时，
    /// 名单保持不变。日志说明原因，以及每个自己的设置要等重启的聊天。
    fn read_again(&self) {
        let sections = match read_file(&self.im_toml).and_then(|file| file.server_sections()) {
            Ok(sections) => sections,
            Err(error) => {
                return log::failed(&format!(
                    "cannot reload {}; the lists stay as they were: {error:#}",
                    self.im_toml.display()
                ));
            }
        };
        let was_served = |platform: &str, chat: &ChatId| self.access.serves(platform, chat);
        let Plan {
            served_chats,
            approvers,
            deferred,
        } = plan(was_served, &self.own_chats, sections);
        log::reloaded(served_chats.len(), approvers.len());
        self.access.replace(served_chats, approvers);
        for (platform, chat, change) in &deferred {
            log::deferred(platform, chat, change);
        }
    }
}

/// 新加的聊天留到重启的内容：它不进名单。
const SERVICE_WAITS: &str =
    "serving the chat waits for a restart: its settings in [[chats]] are not the ones in effect";
/// 已服务的聊天留到重启的内容：重启前按生效中的设置服务。
const SETTINGS_WAIT: &str =
    "its settings in [[chats]] change at a restart: the chat is served with the ones in effect until then";

/// 一次重读如何处理读到的文件：交给服务端的名单，以及告知运维人员的、留到重启的内容。
struct Plan {
    served_chats: Vec<(String, ChatId)>,
    approvers: Vec<(String, UserId)>,
    /// 文件给的自己的设置与生效中的不同的聊天，各带留到重启的内容
    /// （[`SERVICE_WAITS`] 或 [`SETTINGS_WAIT`]）。
    deferred: Vec<(String, ChatId, &'static str)>,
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
        deferred: Vec::new(),
    };
    for (platform, chat) in listed {
        if own(&chats, &platform, &chat) == own(in_effect, &platform, &chat) {
            plan.served_chats.push((platform, chat));
        } else if was_served(&platform, &chat) {
            // 既要指明也要服务：两个名单各一份。
            plan.deferred.push((platform.clone(), chat.clone(), SETTINGS_WAIT));
            plan.served_chats.push((platform, chat));
        } else {
            plan.deferred.push((platform, chat, SERVICE_WAITS));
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
            "[slack]\n[access]\nchats = [{}]\napprovers = [\"slack:U1\"]\n[sessions]\ndir = \"d\"\n{own}",
            listed.join(", ")
        );
        ConfigFile::parse(&text).unwrap().server_sections().unwrap()
    }

    /// 在 slack 上服务 `served`、以 `start` 启动的服务端里，重读 `file` 会做什么。
    fn planned(served: &[&str], start: &ServerSections, file: ServerSections) -> Plan {
        let was_served = |platform: &str, chat: &ChatId| platform == "slack" && served.contains(&chat.0.as_str());
        plan(was_served, &start.chats, file)
    }

    fn slack(chat: &str) -> (String, ChatId) {
        ("slack".into(), ChatId(chat.into()))
    }

    /// slack 的聊天 `chat` 把 `change` 留到重启。
    fn waits(chat: &str, change: &'static str) -> (String, ChatId, &'static str) {
        ("slack".into(), ChatId(chat.into()), change)
    }

    #[test]
    fn a_new_chat_with_settings_of_its_own_is_held_back_and_named() {
        let start = file(&["C1"], "");
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], PROD));
        assert_eq!(plan.served_chats, [slack("C1")]);
        assert_eq!(plan.deferred, [waits("C2", SERVICE_WAITS)]);
    }

    #[test]
    fn a_new_chat_without_settings_of_its_own_is_served() {
        let start = file(&["C1"], "");
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], ""));
        assert_eq!(plan.served_chats, [slack("C1"), slack("C2")]);
        assert_eq!(plan.deferred, []);
    }

    #[test]
    fn a_new_chat_with_the_settings_in_effect_is_served() {
        // 被早先的一次重读连同其条目移出名单，现在又带着这个条目回来了。
        let start = file(&["C1", "C2"], PROD);
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], PROD));
        assert_eq!(plan.served_chats, [slack("C1"), slack("C2")]);
        assert_eq!(plan.deferred, []);
    }

    #[test]
    fn a_new_chat_without_the_settings_in_effect_for_it_is_held_back_and_named() {
        // 回到名单上，却没有启动时读到的那个条目：否则它会按那个条目服务。
        let start = file(&["C1", "C2"], PROD);
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], ""));
        assert_eq!(plan.served_chats, [slack("C1")]);
        assert_eq!(plan.deferred, [waits("C2", SERVICE_WAITS)]);
    }

    #[test]
    fn a_served_chat_whose_settings_the_file_changes_or_drops_stays_served_and_is_named() {
        let start = file(&["C1", "C2"], PROD);
        for own in [PROD.replace("slack:U9", "slack:U8"), String::new()] {
            let plan = planned(&["C1", "C2"], &start, file(&["C1", "C2"], &own));
            assert_eq!(plan.served_chats, [slack("C1"), slack("C2")], "{own}");
            assert_eq!(plan.deferred, [waits("C2", SETTINGS_WAIT)], "{own}");
        }
    }

    #[test]
    fn a_served_chat_that_the_file_gives_settings_of_its_own_stays_served_and_is_named() {
        let start = file(&["C1", "C2"], "");
        let plan = planned(&["C1", "C2"], &start, file(&["C1", "C2"], PROD));
        assert_eq!(plan.served_chats, [slack("C1"), slack("C2")]);
        assert_eq!(plan.deferred, [waits("C2", SETTINGS_WAIT)]);
    }

    #[test]
    fn a_chat_the_file_no_longer_serves_is_dropped() {
        let start = file(&["C1", "C2"], PROD);
        let plan = planned(&["C1", "C2"], &start, file(&["C1"], ""));
        assert_eq!(plan.served_chats, [slack("C1")]);
        assert_eq!(plan.deferred, []);
    }

    #[test]
    fn the_approvers_are_those_of_the_file_whatever_is_held_back() {
        let start = file(&["C1"], "");
        let plan = planned(&["C1"], &start, file(&["C1", "C2"], PROD));
        assert_eq!(plan.approvers, [("slack".to_string(), UserId("U1".into()))]);
    }
}
