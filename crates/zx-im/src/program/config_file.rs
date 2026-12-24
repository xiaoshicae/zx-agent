//! im.toml，IM 服务的配置：服务端的各段（已检查），以及每个平台一段，只有那个平台能检查。

use std::collections::HashSet;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use zx_app::config::{Credentials, Holds, expand_table, parse_toml, read_text};

use crate::server::check_peers;
use crate::{Access, CardLabels, ChatId, DailyLimit, InvalidDailyLimit, Peer, Replies, ServerConfig, Trigger, UserId};

/// im.toml 中属于服务端的段；其余每段配置以其名字登记的平台。
const SERVER_SECTIONS: [&str; 9] = [
    "access",
    "limits",
    "sessions",
    "worktrees",
    "replies",
    "cardLabels",
    "schedules",
    "chats",
    "peers",
];
/// 定时任务的最短间隔：每次都会在聊天里发消息并运行模型，所以比每分钟一次更频繁就只是噪音和成本，
/// 而不是盯守。
const MIN_SCHEDULE_SECS: u64 = 60;
/// 没有写 `worktrees.maxAgeDays` 时，对话的 worktree 在多少天没有人说话后删掉。
const DEFAULT_WORKTREE_DAYS: u32 = 3;

type ServedChats = Vec<(String, ChatId)>;
type Approvers = Vec<(String, UserId)>;

/// IM 服务的配置文件：服务端的各段，以及每个平台一段。
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ConfigFile {
    access: AccessSection,
    #[serde(default)]
    pub(super) limits: LimitsSection,
    sessions: SessionsSection,
    /// 有这一段时，每个对话在自己的 git worktree 里工作。
    pub(super) worktrees: Option<WorktreesSection>,
    /// 服务端在回答之外发出的文案；每个字段都可选，默认为英文。
    #[serde(default)]
    pub(super) replies: Replies,
    /// 各平台审批卡片上的文案；每个字段都可选，默认为英文。
    #[serde(default)]
    pub(super) card_labels: CardLabels,
    /// 服务端按固定间隔开始的对话，`[[schedules]]`。
    #[serde(default)]
    schedules: Vec<ScheduleSection>,
    /// 有自己的 agent、审批人或每日上限的聊天，`[[chats]]`。
    #[serde(default)]
    chats: Vec<ChatSection>,
    /// 可以与服务端的 agent 互相 @ 的其他 agent，`[[peers]]`。
    #[serde(default)]
    peers: Vec<PeerSection>,
    /// 各平台的段，按名字区分：文件中除服务端各段以外剩下的部分，其中的占位符没有替换，
    /// 由平台自己替换。
    #[serde(skip)]
    pub(super) platforms: Vec<(String, toml::Table)>,
    /// 服务端各段中的凭据：Postgres 的连接串。
    #[serde(skip)]
    pub(super) credentials: Credentials,
}

/// 文件中服务端的各段，已检查。
pub(super) struct ServerSections {
    pub(super) served_chats: ServedChats,
    pub(super) approvers: Approvers,
    pub(super) chats: Vec<OwnChat>,
    pub(super) peers: Vec<Peer>,
    pub(super) daily: DailyLimit,
    pub(super) schedules: Vec<(Duration, Trigger)>,
    pub(super) sessions: SessionsIn,
}

impl ConfigFile {
    /// 文件中服务端的各段，已检查。只依据文件自己，配置的平台就是它有段的那些，
    /// 所以重读与重启对同一份文件的判断相同。
    pub(super) fn server_sections(&self) -> Result<ServerSections> {
        let platforms: HashSet<&str> = self.platforms.iter().map(|(name, _)| name.as_str()).collect();
        let (served_chats, approvers) = access(&self.access, &platforms)?;
        let chats = chats(&self.chats, &served_chats)?;
        let peers = peers(&self.peers, &platforms)?;
        let daily = self.limits.daily()?;
        let schedules = schedules(&self.schedules, &served_chats)?;
        Ok(ServerSections {
            served_chats,
            approvers,
            chats,
            peers,
            daily,
            schedules,
            sessions: self.sessions.sessions_in()?,
        })
    }

    /// `text` 中的文件：服务端的各段（已检查，占位符已替换），以及其余各段，
    /// 只有它们指定的平台能检查。
    pub(super) fn parse(text: &str) -> Result<Self> {
        let mut server = toml::Table::new();
        let mut platforms = Vec::new();
        for (key, value) in parse_toml::<toml::Table>(text)? {
            if SERVER_SECTIONS.contains(&key.as_str()) {
                server.insert(key, value);
                continue;
            }
            let toml::Value::Table(section) = value else {
                bail!("unknown key `{key}`: a platform is configured by a section, such as [slack]");
            };
            platforms.push((key, section));
        }
        let credentials = expand_table(&mut server, &holds)?;
        let mut file: Self = toml::Value::Table(server).try_into()?;
        file.platforms = platforms;
        file.credentials = credentials;
        Ok(file)
    }
}

/// 服务端各段中每个字符串的性质：Postgres 的连接串可能含有密码，是凭据。
fn holds(keys: &[&str]) -> Holds {
    match keys {
        ["sessions", "postgresUrl"] => Holds::Credential,
        _ => Holds::Text,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AccessSection {
    /// 机器人在其中回答的聊天，写作 `platform:id`。
    chats: Vec<String>,
    /// 可以审批的用户，写作 `platform:id`。
    #[serde(default)]
    approvers: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct LimitsSection {
    max_running: Option<NonZeroUsize>,
    max_conversations: Option<NonZeroUsize>,
    max_pending_messages: Option<NonZeroUsize>,
    max_pending_bytes: Option<NonZeroUsize>,
    /// 没有人说话时，一个线程里连续接下多少条同伴的消息。
    max_peer_turns: Option<NonZeroUsize>,
    idle_secs: Option<NonZeroU64>,
    /// 回答超过这个字符数时以文件发出。
    long_answer_chars: Option<NonZeroUsize>,
    /// 所有聊天的工作一天可以用多少：token（输入加输出）与成本。
    daily_tokens: Option<NonZeroU64>,
    daily_cost: Option<f64>,
}

impl LimitsSection {
    /// 所有聊天的工作一天可以用多少，已检查。
    fn daily(&self) -> Result<DailyLimit> {
        daily_limit(self.daily_tokens, self.daily_cost, "limits")
    }
}

/// 会话与程序的各存储放在哪里：`dir` 或 `postgresUrl`。
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SessionsSection {
    /// 一个存放文件的目录，在进程自己的磁盘或持久卷上。
    dir: Option<PathBuf>,
    /// Postgres 的连接串，部署的各副本共用，占位符已替换：是凭据。
    postgres_url: Option<String>,
}

/// 会话与程序的各存储放在哪里，按 `[sessions]` 所写。
#[derive(Debug, PartialEq)]
pub(super) enum SessionsIn {
    /// 这个目录里的文件。
    Dir(PathBuf),
    /// 连接串为 `url` 的 Postgres，连接串里可能有密码。
    Postgres { url: String },
}

impl SessionsSection {
    /// 这一段把会话放在哪里：目录或 Postgres，二者选一。
    fn sessions_in(&self) -> Result<SessionsIn> {
        match (&self.dir, &self.postgres_url) {
            (Some(dir), None) => Ok(SessionsIn::Dir(dir.clone())),
            (None, Some(url)) => {
                ensure!(!url.trim().is_empty(), "sessions.postgresUrl is empty");
                Ok(SessionsIn::Postgres { url: url.clone() })
            }
            _ => bail!("sessions: give dir or postgresUrl, one of them"),
        }
    }
}

/// 各对话的 git worktree 放在哪里，留多久。
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct WorktreesSection {
    pub(super) dir: PathBuf,
    max_age_days: Option<u32>,
}

impl WorktreesSection {
    /// 多少天没有人说话后删掉对话的 worktree；写 0 时从不删，为 `None`。
    pub(super) fn max_age_days(&self) -> Option<NonZeroU32> {
        NonZeroU32::new(self.max_age_days.unwrap_or(DEFAULT_WORKTREE_DAYS))
    }
}

/// `[[schedules]]` 中的一项：每隔 `every_secs` 在 `chat` 里开始一个对话。
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ScheduleSection {
    /// 在定时任务中唯一：它的对话的来源是 `schedule:<name>`。
    name: String,
    /// 一个服务的聊天，写作 `platform:id`。
    chat: String,
    every_secs: u64,
    /// 向模型提的问题。
    prompt: String,
    /// 开启每个线程的那条消息写什么；默认为名字。
    title: Option<String>,
}

/// `[[chats]]` 中的一项：服务端所服务的某个聊天自己的设置。
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ChatSection {
    /// 一个服务的聊天，写作 `platform:id`，在各聊天中只出现一次。
    chat: String,
    /// 它的对话所用的 agent，按名字：zx-agent 主目录下的 `agents/<agent>.md`，或一个内置 agent。
    agent: Option<String>,
    /// 谁可以在其中审批，写作其平台上的 `platform:id`，取代 `access.approvers`。
    approvers: Option<Vec<String>>,
    /// 它的工作一天可以用多少：token（输入加输出）与成本。
    daily_tokens: Option<NonZeroU64>,
    daily_cost: Option<f64>,
}

/// `[[chats]]` 中的一个聊天，已检查：它自己的设置，agent 按名字给出。文件给出的内容相同、
/// 审批人顺序也相同时，两者相等：重读时把文件给某个聊天的设置与启动时读到的比较。
#[derive(Clone, Debug, PartialEq)]
pub(super) struct OwnChat {
    pub(super) platform: String,
    pub(super) chat: ChatId,
    pub(super) agent: Option<String>,
    pub(super) approvers: Option<Vec<UserId>>,
    pub(super) daily: DailyLimit,
}

/// 文件中有自己设置的聊天，已检查：每项指定 `served_chats` 中的一个聊天，只出现一次，并给出 agent、
/// 审批人（须在该聊天的平台上）或每日上限。agent 是否存在要到构建它时才知道。
fn chats(sections: &[ChatSection], served_chats: &ServedChats) -> Result<Vec<OwnChat>> {
    let mut given = HashSet::new();
    let mut chats = Vec::with_capacity(sections.len());
    for section in sections {
        let (platform, chat) = served_chat(&section.chat, served_chats, "chats")?;
        let field = format!("chats {:?}", section.chat);
        ensure!(
            given.insert((platform.clone(), chat.clone())),
            "{field}: the chat is given more than once"
        );
        let daily = daily_limit(section.daily_tokens, section.daily_cost, &field)?;
        ensure!(
            section.agent.is_some() || section.approvers.is_some() || daily != DailyLimit::default(),
            "{field}: give agent, approvers, dailyTokens or dailyCost"
        );
        let approvers = match &section.approvers {
            Some(listed) => Some(approvers_on(listed, &platform, &format!("{field}.approvers"))?),
            None => None,
        };
        chats.push(OwnChat {
            platform,
            chat,
            agent: section.agent.clone(),
            approvers,
            daily,
        });
    }
    Ok(chats)
}

/// `[[peers]]` 中的一项：另一个 agent，在平台上是另一个机器人。
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct PeerSection {
    /// 它在平台上的用户，写作 `platform:id`。
    user: String,
    /// agent 对它的称呼。
    name: String,
    /// 它负责什么，写给 agent 看。
    description: String,
}

/// 文件中的同伴，已检查（[`check_peers`]）：每个都在 `platforms` 之一上。
fn peers(sections: &[PeerSection], platforms: &HashSet<&str>) -> Result<Vec<Peer>> {
    let mut peers = Vec::with_capacity(sections.len());
    for section in sections {
        let (platform, user) = entry(&section.user, platforms, "peers")?;
        peers.push(Peer {
            platform,
            user: UserId(user),
            name: section.name.clone(),
            description: section.description.clone(),
        });
    }
    check_peers(&peers).map_err(anyhow::Error::msg)?;
    Ok(peers)
}

/// `field` 规定的一天工作可用量：`tokens` 与 `cost`，按上限接受的形式。拒绝的值会指明是 `field`
/// 的哪个键给出的。
fn daily_limit(tokens: Option<NonZeroU64>, cost: Option<f64>, field: &str) -> Result<DailyLimit> {
    DailyLimit::new(tokens, cost).map_err(|error| match error {
        InvalidDailyLimit::Cost(cost) => anyhow::anyhow!("{field}.dailyCost: a positive amount, not {cost}"),
    })
}

/// 为 `field` 列出的 `platform:id` 条目 `listed` 中的用户，各自在 `platform` 上。
fn approvers_on(listed: &[String], platform: &str, field: &str) -> Result<Vec<UserId>> {
    let mut users = Vec::with_capacity(listed.len());
    for user in listed {
        let (on, id) = split(user, field)?;
        ensure!(
            on == platform,
            "{field}: \"{on}:{id}\" is on another platform than the chat"
        );
        users.push(UserId(id.into()));
    }
    Ok(users)
}

/// 文件中的定时任务，已检查：每项带着它的间隔和它请求的触发。每项指定 `served_chats` 中的一个聊天，
/// 并有唯一的名字、提示词和至少一分钟的间隔。
fn schedules(sections: &[ScheduleSection], served_chats: &ServedChats) -> Result<Vec<(Duration, Trigger)>> {
    let mut names = HashSet::new();
    let mut schedules = Vec::with_capacity(sections.len());
    for section in sections {
        let name = section.name.as_str();
        ensure!(!name.trim().is_empty(), "schedules: a schedule has an empty name");
        ensure!(
            names.insert(name),
            "schedules: more than one schedule is named {name:?}"
        );
        let field = format!("schedules {name:?}");
        let (platform, chat) = served_chat(&section.chat, served_chats, &format!("{field}.chat"))?;
        ensure!(
            section.every_secs >= MIN_SCHEDULE_SECS,
            "{field}.everySecs: at least {MIN_SCHEDULE_SECS}"
        );
        ensure!(!section.prompt.trim().is_empty(), "{field}.prompt is empty");
        let trigger = Trigger {
            platform,
            chat,
            title: section.title.clone().unwrap_or_else(|| name.to_string()),
            prompt: section.prompt.clone(),
            source: format!("schedule:{name}"),
        };
        schedules.push((Duration::from_secs(section.every_secs), trigger));
    }
    Ok(schedules)
}

/// `path` 处的 IM 服务配置文件，与 config.toml 的读法相同：大小在上限以内的普通 UTF-8 文件。
/// 在启动和每次重读时读取：一次小而有界的读取。
pub(super) fn read_file(path: &Path) -> Result<ConfigFile> {
    let text = read_text(path)?;
    ConfigFile::parse(&text).with_context(|| format!("invalid IM service configuration {}", path.display()))
}

/// 机器人在其中回答的聊天与可以审批的用户，各自在一个已配置的平台上。
fn access(section: &AccessSection, platforms: &HashSet<&str>) -> Result<(ServedChats, Approvers)> {
    let served_chats = entries(&section.chats, platforms, "access.chats")?
        .into_iter()
        .map(|(platform, id)| (platform, ChatId(id)))
        .collect();
    let approvers = entries(&section.approvers, platforms, "access.approvers")?
        .into_iter()
        .map(|(platform, id)| (platform, UserId(id)))
        .collect();
    Ok((served_chats, approvers))
}

/// 文件给出的服务端设置：覆盖默认值的上限、文案，以及谁可以使用服务端。
pub(super) fn server_config(limits: &LimitsSection, replies: Replies, access: Access) -> ServerConfig {
    let defaults = ServerConfig::default();
    ServerConfig {
        access,
        replies,
        max_running: limits.max_running.unwrap_or(defaults.max_running),
        max_conversations: limits.max_conversations.unwrap_or(defaults.max_conversations),
        max_pending_messages: limits.max_pending_messages.unwrap_or(defaults.max_pending_messages),
        max_pending_bytes: limits.max_pending_bytes.unwrap_or(defaults.max_pending_bytes),
        max_peer_turns: limits.max_peer_turns.unwrap_or(defaults.max_peer_turns),
        idle: limits
            .idle_secs
            .map_or(defaults.idle, |secs| Duration::from_secs(secs.get())),
        long_answer_chars: limits.long_answer_chars.unwrap_or(defaults.long_answer_chars),
        ..defaults
    }
}

/// 为 `field` 给出的 `platform:id` 条目 `chat` 所指的聊天，须在 `served_chats` 中。
fn served_chat(chat: &str, served_chats: &ServedChats, field: &str) -> Result<(String, ChatId)> {
    let (platform, id) = split(chat, field)?;
    let served = (platform.to_string(), ChatId(id.into()));
    ensure!(
        served_chats.contains(&served),
        "{field}: {chat:?} is not in access.chats"
    );
    Ok(served)
}

/// 拆分 `platform:id` 条目，每个都须指定一个已配置的平台（[`entry`]）。
fn entries(entries: &[String], platforms: &HashSet<&str>, field: &str) -> Result<Vec<(String, String)>> {
    entries.iter().map(|listed| entry(listed, platforms, field)).collect()
}

/// 拆分 `field` 的 `platform:id` 条目 `entry`，它须指定一个已配置的平台。
fn entry(entry: &str, platforms: &HashSet<&str>, field: &str) -> Result<(String, String)> {
    let (platform, id) = split(entry, field)?;
    ensure!(
        platforms.contains(platform),
        "{field}: {entry:?} names {platform:?}, which is not configured"
    );
    Ok((platform.to_string(), id.to_string()))
}

/// `field` 的条目 `entry` 的平台与 id，写作 `platform:id`。
fn split<'a>(entry: &'a str, field: &str) -> Result<(&'a str, &'a str)> {
    entry
        .split_once(':')
        .filter(|(platform, id)| !platform.is_empty() && !id.is_empty())
        .with_context(|| format!("{field}: {entry:?} is not of the form platform:id"))
}

/// 一个不配置任何平台的文件中服务端的各段。
#[cfg(test)]
pub(super) const SERVER: &str = "[access]\nchats = []\n[sessions]\ndir = \"d\"\n";

#[cfg(test)]
mod tests {
    use super::*;

    fn slack_only() -> HashSet<&'static str> {
        HashSet::from(["slack"])
    }

    #[test]
    fn the_file_is_read_within_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("im.toml");
        let file = "[slack]\n[access]\nchats = []\n[sessions]\ndir = \"/data/sessions\"\n";
        std::fs::write(&path, format!("{file}# {}", "x".repeat(64 * 1024))).unwrap();
        assert!(format!("{:#}", read_file(&path).err().unwrap()).contains("exceeds"));
    }

    #[test]
    fn the_deployment_example_is_a_valid_configuration() {
        // Kubernetes 部署起步用的 im.toml，按读取 --config 的方式读取。
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/kubernetes/im/im.example.toml");
        if let Err(error) = read_file(&path) {
            panic!("{error:#}");
        }
    }

    #[test]
    fn entries_split_at_the_first_colon() {
        let parsed = entries(&["slack:C1".into(), "slack:a:b".into()], &slack_only(), "f").unwrap();
        assert_eq!(parsed, [("slack".into(), "C1".into()), ("slack".into(), "a:b".into())]);
    }

    #[test]
    fn entries_without_a_platform_or_an_id_are_refused() {
        for entry in ["C1", ":C1", "slack:"] {
            let error = entries(&[entry.into()], &slack_only(), "access.chats").unwrap_err();
            assert!(error.to_string().contains("platform:id"), "{entry}: {error}");
        }
    }

    #[test]
    fn entries_for_an_unconfigured_platform_are_refused() {
        let error = entries(&["teams:C1".into()], &slack_only(), "access.approvers").unwrap_err();
        assert!(error.to_string().contains("not configured"), "{error}");
    }

    #[test]
    fn the_platforms_are_those_the_file_itself_configures() {
        let served = "[access]\nchats = [\"slack:C1\", \"feishu:oc_1\"]\n[sessions]\ndir = \"d\"\n";
        let checked = |platforms: &str| ConfigFile::parse(&format!("{platforms}{served}"))?.server_sections();
        assert!(checked("[slack]\n[feishu]\n").is_ok());
        let error = checked("[slack]\n").err().unwrap().to_string();
        assert!(error.contains("names \"feishu\", which is not configured"), "{error}");
    }

    /// 服务 slack:C1 的文件中的定时任务，`schedules` 跟在服务端各段之后。
    fn checked_schedules(schedules: &str) -> Result<Vec<(Duration, Trigger)>> {
        let config = format!("[slack]\n[access]\nchats = [\"slack:C1\"]\n[sessions]\ndir = \"d\"\n{schedules}");
        Ok(ConfigFile::parse(&config)?.server_sections()?.schedules)
    }

    const HOURLY: &str =
        "[[schedules]]\nname = \"hourly\"\nchat = \"slack:C1\"\neverySecs = 3600\nprompt = \"look around\"\n";

    #[test]
    fn a_schedule_asks_for_its_prompt_in_its_chat_with_its_name_as_title_and_source() {
        let schedules = checked_schedules(HOURLY).unwrap();
        let trigger = Trigger {
            platform: "slack".into(),
            chat: ChatId("C1".into()),
            title: "hourly".into(),
            prompt: "look around".into(),
            source: "schedule:hourly".into(),
        };
        assert_eq!(schedules, [(Duration::from_secs(3600), trigger)]);
        let titled = checked_schedules(&format!("{HOURLY}title = \"Hourly check\"\n")).unwrap();
        assert_eq!(titled[0].1.title, "Hourly check");
    }

    #[test]
    fn a_schedule_that_cannot_run_as_written_is_refused() {
        let cases = [
            (HOURLY.replace("slack:C1", "slack:C2"), "is not in access.chats"),
            (HOURLY.replace("slack:C1", "C1"), "is not of the form platform:id"),
            (HOURLY.replace("3600", "59"), "everySecs: at least 60"),
            (HOURLY.replace("look around", " "), "prompt is empty"),
            (HOURLY.replace("\"hourly\"", "\"\""), "empty name"),
            (
                format!("{HOURLY}{HOURLY}"),
                "more than one schedule is named \"hourly\"",
            ),
            (format!("{HOURLY}cron = \"0 * * * *\"\n"), "unknown field `cron`"),
        ];
        for (schedules, expected) in cases {
            let error = format!("{:#}", checked_schedules(&schedules).unwrap_err());
            assert!(
                error.contains(expected),
                "{schedules}: expected {expected:?} in {error}"
            );
        }
    }

    /// 服务 slack:C1 与 feishu:oc_1 的文件中的聊天，`chats` 跟在服务端各段之后。
    fn checked_chats(chats: &str) -> Result<Vec<OwnChat>> {
        let access = "[access]\nchats = [\"slack:C1\", \"feishu:oc_1\"]\n[sessions]\ndir = \"d\"\n";
        let file = ConfigFile::parse(&format!("[slack]\n[feishu]\n{access}{chats}"))?;
        Ok(file.server_sections()?.chats)
    }

    const PROD: &str = "[[chats]]\nchat = \"slack:C1\"\nagent = \"prod\"\napprovers = [\"slack:U9\"]\n";

    #[test]
    fn a_chat_has_an_agent_and_approvers_of_its_own() {
        let prod = OwnChat {
            platform: "slack".into(),
            chat: ChatId("C1".into()),
            agent: Some("prod".into()),
            approvers: Some(vec![UserId("U9".into())]),
            daily: DailyLimit::default(),
        };
        assert_eq!(checked_chats(PROD).unwrap(), [prod]);
        // 有其中一项就够了：另一项沿用服务端的。
        let agent_only = checked_chats(&PROD.replace("approvers = [\"slack:U9\"]\n", "")).unwrap();
        assert_eq!(
            (agent_only[0].agent.as_deref(), &agent_only[0].approvers),
            (Some("prod"), &None)
        );
    }

    #[test]
    fn a_chat_that_cannot_be_used_as_written_is_refused() {
        let cases = [
            (
                PROD.replace("slack:C1", "slack:C2"),
                "chats: \"slack:C2\" is not in access.chats",
            ),
            (PROD.replace("slack:C1", "C1"), "is not of the form platform:id"),
            (
                format!("{PROD}{PROD}"),
                "chats \"slack:C1\": the chat is given more than once",
            ),
            (
                "[[chats]]\nchat = \"slack:C1\"\n".to_string(),
                "chats \"slack:C1\": give agent, approvers, dailyTokens or dailyCost",
            ),
            (
                PROD.replace("slack:U9", "feishu:ou_9"),
                "chats \"slack:C1\".approvers: \"feishu:ou_9\" is on another platform than the chat",
            ),
            (format!("{PROD}model = \"m\"\n"), "unknown field `model`"),
        ];
        for (chats, expected) in cases {
            let error = format!("{:#}", checked_chats(&chats).unwrap_err());
            assert!(error.contains(expected), "{chats}: expected {expected:?} in {error}");
        }
    }

    /// 只配置 slack 的文件中的同伴，`peers` 跟在服务端各段之后。
    fn checked_peers(peers: &str) -> Result<Vec<Peer>> {
        Ok(ConfigFile::parse(&format!("[slack]\n{SERVER}{peers}"))?
            .server_sections()?
            .peers)
    }

    const REVIEWER: &str = "[[peers]]\nuser = \"slack:U2\"\nname = \"reviewer\"\ndescription = \"reviews changes\"\n";

    #[test]
    fn the_agents_it_works_with_are_listed_by_their_users() {
        let reviewer = Peer {
            platform: "slack".into(),
            user: UserId("U2".into()),
            name: "reviewer".into(),
            description: "reviews changes".into(),
        };
        assert_eq!(checked_peers(REVIEWER).unwrap(), [reviewer]);
    }

    #[test]
    fn a_peer_that_cannot_be_used_as_written_is_refused() {
        let cases = [
            (REVIEWER.replace("slack:U2", "U2"), "is not of the form platform:id"),
            (REVIEWER.replace("slack:U2", "teams:U2"), "which is not configured"),
            (
                REVIEWER.replace("\"reviewer\"", "\" \""),
                "the peer slack:U2 has an empty name",
            ),
            (
                REVIEWER.replace("reviews changes", ""),
                "the peer slack:U2 has an empty description",
            ),
            (
                format!("{REVIEWER}{}", REVIEWER.replace("slack:U2", "slack:U3")),
                "more than one peer on slack has the name \"reviewer\"",
            ),
            (
                format!("{REVIEWER}{}", REVIEWER.replace("reviewer", "tester")),
                "more than one peer on slack has the user \"U2\"",
            ),
            (format!("{REVIEWER}model = \"m\"\n"), "unknown field `model`"),
        ];
        for (peers, expected) in cases {
            let error = format!("{:#}", checked_peers(&peers).unwrap_err());
            assert!(error.contains(expected), "{peers}: expected {expected:?} in {error}");
        }
    }

    #[test]
    fn daily_limits_are_read_for_all_chats_and_for_one() {
        let file = ConfigFile::parse(&format!("{SERVER}[limits]\ndailyTokens = 1000\ndailyCost = 2.5\n")).unwrap();
        assert_eq!(
            file.limits.daily().unwrap(),
            DailyLimit::new(NonZeroU64::new(1000), Some(2.5)).unwrap()
        );
        let one = checked_chats("[[chats]]\nchat = \"slack:C1\"\ndailyTokens = 10\n").unwrap();
        assert_eq!(
            (one[0].daily, one[0].agent.as_deref()),
            (DailyLimit::new(NonZeroU64::new(10), None).unwrap(), None)
        );
    }

    #[test]
    fn a_daily_limit_of_nothing_or_of_no_amount_is_refused() {
        for cost in ["0.0", "-1.0", "nan", "inf"] {
            let file = ConfigFile::parse(&format!("{SERVER}[limits]\ndailyCost = {cost}\n")).unwrap();
            let error = format!("{:#}", file.limits.daily().unwrap_err());
            assert!(error.contains("limits.dailyCost: a positive amount"), "{cost}: {error}");
            let chat = format!("[[chats]]\nchat = \"slack:C1\"\ndailyCost = {cost}\n");
            let error = format!("{:#}", checked_chats(&chat).unwrap_err());
            assert!(
                error.contains("chats \"slack:C1\".dailyCost: a positive amount"),
                "{cost}: {error}"
            );
        }
        assert!(ConfigFile::parse(&format!("{SERVER}[limits]\ndailyTokens = 0\n")).is_err());
    }

    #[test]
    fn a_syntax_error_does_not_quote_the_credential_on_its_line() {
        let error = ConfigFile::parse("[slack]\nappToken = xapp-secret\n").err().unwrap();
        let error = format!("{error:#}");
        assert!(error.starts_with("line 2, column 12: "), "{error}");
        assert!(!error.contains("xapp-secret"), "{error}");
    }

    #[test]
    fn request_limit_reply_can_be_configured() {
        let config = format!("{SERVER}[replies]\nmodelRequestLimit = \"limit\"\n");
        let file = ConfigFile::parse(&config).unwrap();
        assert_eq!(file.replies.model_request_limit, "limit");
    }

    #[test]
    fn a_configuration_needs_access_and_a_session_directory() {
        assert!(ConfigFile::parse("[slack]\n").is_err());
        let file = ConfigFile::parse("[slack]\n[access]\nchats = []\n[sessions]\ndir = \"/data/sessions\"\n").unwrap();
        assert_eq!(file.platforms, [("slack".to_string(), toml::Table::new())]);
        assert_eq!(
            file.sessions.sessions_in().unwrap(),
            SessionsIn::Dir("/data/sessions".into())
        );
    }

    #[test]
    fn the_sessions_are_kept_in_a_directory_or_in_postgres_one_of_them() {
        let file = |section: &str| ConfigFile::parse(&format!("[access]\nchats = []\n[sessions]\n{section}"));
        let sessions = |section: &str| file(section)?.sessions.sessions_in();
        let url = "postgres://zx:secret@db.internal:5432/zx";
        assert_eq!(
            sessions(&format!("postgresUrl = \"{url}\"\n")).unwrap(),
            SessionsIn::Postgres { url: url.into() }
        );
        // 即使原样写出，连接串也同样是凭据。
        let written = file(&format!("postgresUrl = \"{url}\"\n")).unwrap();
        assert_eq!(written.credentials.values, [url]);
        for (section, expected) in [
            ("", "give dir or postgresUrl, one of them"),
            (
                "dir = \"d\"\npostgresUrl = \"postgres://\"\n",
                "give dir or postgresUrl, one of them",
            ),
            ("postgresUrl = \" \"\n", "sessions.postgresUrl is empty"),
            ("postgresUrlEnv = \"URL\"\n", "unknown field `postgresUrlEnv`"),
            (
                "postgresUrl = \"${ZX_IM_TEST_UNSET_URL}\"\n",
                "sessions.postgresUrl: names ${ZX_IM_TEST_UNSET_URL}, which is not set",
            ),
        ] {
            let error = format!("{:#}", sessions(section).unwrap_err());
            assert!(error.contains(expected), "{section}: expected {expected:?} in {error}");
        }
    }

    #[test]
    fn worktrees_are_kept_for_three_days_unless_the_file_says_otherwise() {
        let section = |text: &str| ConfigFile::parse(&format!("{SERVER}{text}")).map(|file| file.worktrees);
        assert!(section("").unwrap().is_none());
        for (max_age, days) in [
            ("", NonZeroU32::new(3)),
            ("maxAgeDays = 14", NonZeroU32::new(14)),
            ("maxAgeDays = 0", None),
        ] {
            let worktrees = section(&format!("[worktrees]\ndir = \"/data/worktrees\"\n{max_age}\n"));
            let worktrees = worktrees.unwrap().unwrap();
            assert_eq!(worktrees.dir, Path::new("/data/worktrees"));
            assert_eq!(worktrees.max_age_days(), days, "{max_age:?}");
        }
        for (text, expected) in [
            ("[worktrees]\n", "missing field `dir`"),
            (
                "[worktrees]\ndir = \"d\"\nbranch = \"main\"\n",
                "unknown field `branch`",
            ),
        ] {
            let error = format!("{:#}", section(text).err().unwrap());
            assert!(error.contains(expected), "{text}: expected {expected:?} in {error}");
        }
    }

    #[test]
    fn the_strings_of_the_servers_sections_name_variables_and_only_the_url_is_a_credential() {
        let path = std::env::var("PATH").unwrap();
        let file = ConfigFile::parse(
            "[access]\nchats = []\n[sessions]\ndir = \"${PATH}/sessions\"\n[replies]\nworking = \"$5 or $$5\"\n",
        )
        .unwrap();
        assert_eq!(
            file.sessions.sessions_in().unwrap(),
            SessionsIn::Dir(format!("{path}/sessions").into())
        );
        assert_eq!(file.replies.working, "$5 or $5");
        assert_eq!(file.credentials, Credentials::default());
    }

    #[test]
    fn an_unknown_key_before_the_first_section_is_refused() {
        // 放在某一段之后，它就属于那一段了。
        let error = format!("{:#}", ConfigFile::parse(&format!("typo = 1\n{SERVER}")).err().unwrap());
        assert!(error.contains("unknown key `typo`"), "{error}");
    }

    #[test]
    fn a_limit_of_zero_is_refused() {
        for name in [
            "maxRunning",
            "maxConversations",
            "maxPendingMessages",
            "maxPendingBytes",
            "maxPeerTurns",
            "idleSecs",
            "longAnswerChars",
        ] {
            assert!(ConfigFile::parse(&format!("{SERVER}[limits]\n{name} = 0\n")).is_err());
        }
    }

    #[test]
    fn the_approval_timeout_is_not_a_limit_of_im_toml() {
        // 它属于 config.toml，与 chat 和 acp 共用。
        assert!(ConfigFile::parse(&format!("{SERVER}[limits]\napprovalTimeoutSecs = 60\n")).is_err());
    }
}
