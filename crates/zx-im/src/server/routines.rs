//! 常驻任务（[`Routine`]）：人在对话里设下的、到点就在那里反复做的事；以及只做一次的回看：说好到时候再看一眼。
//! 服务端的全部（[`Routines`]），以及按时刻开始它们。
//!
//! 它们存在 backlog 里（[`ChatStore`]）。到点时请求一次触发（[`TriggerKind`]），此后与别的触发一样：
//! 不丢，也不重复。

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::chat_store::{ChatItem, ChatStore};
use super::timetable::{Once, Timetable, When};
use super::trigger::{Trigger, TriggerError, TriggerKind, TriggerPlace, Triggers, actor_source};
use super::{SessionKey, Shared};
use crate::{Backlog, ChatId, Kept, On};

/// 最多隔多久再看一次钟：机器休眠或校时之后照钟点到点，刚设下或改动的也最多晚这么久。存不下触发时也隔这么久再试。
const MAX_SLEEP: Duration = Duration::from_secs(30);

/// 一个常驻任务，或一次回看。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Routine {
    /// 人与模型对它的称呼，在服务端中唯一。
    pub(crate) id: String,
    /// 它在哪个对话里做，也就是设下它的那个。
    pub(crate) conversation: SessionKey,
    pub(crate) title: String,
    /// 每次到点向模型提的问题。
    pub(crate) prompt: String,
    // 这个版本之前只有时刻表：早先设下的照样读得出。
    #[serde(rename = "timetable")]
    pub(crate) when: When,
    pub(crate) paused: bool,
    /// 下一次到点从这个时刻之后算起，以自 Unix 纪元以来的毫秒数表示：设下、改动或上一次开始的时候。
    after_ms: i64,
    /// 回看是接着几次回看约下的，中间没有人过问。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    in_a_row: u32,
}

/// 没有人过问时，最多接连回看几次：再没有结果就该由人决定，而不是一直看下去。
const MAX_IN_A_ROW: u32 = 20;
/// 回看时向模型提的问题后面的说明。
const LOOK_AGAIN: &str = "You said that you would look at this again now, and somebody counts on it. Nobody is here to \
                          approve anything. Answer with how it stands: your answer is posted here. That it works, or \
                          still does not, is a result, even if it may change again. Only while it is still under way, \
                          such as a build that runs, call check_back again instead of answering: nothing is posted \
                          then.";
/// 回看的来源的开头，后面是它是第几次与它的 ID。
const CHECK_BACK: &str = "check_back";

/// 在回应 `actor` 的运行里约下的回看，是接着几次约下的；`actor` 不是回看时为 `None`。
pub(crate) fn checked_in_a_row(actor: &str) -> Option<u32> {
    let source = actor_source(actor)?.strip_prefix(CHECK_BACK)?;
    let (times, _) = source.strip_prefix(':')?.split_once(':')?;
    times.parse().ok()
}

/// 约下一次回看时给出的内容。
#[derive(Debug)]
pub(crate) struct CheckBack {
    pub(crate) title: String,
    pub(crate) prompt: String,
    pub(crate) once: Once,
    /// 见 [`checked_in_a_row`]；由人约下的为 0。
    pub(crate) in_a_row: u32,
}

/// 设下或改动一个常驻任务时给出的内容；改动时，没有给出的不变。
#[derive(Debug, Default)]
pub(crate) struct Settings {
    pub(crate) title: Option<String>,
    pub(crate) prompt: Option<String>,
    pub(crate) cron: Option<String>,
    pub(crate) time_zone: Option<String>,
    pub(crate) paused: Option<bool>,
}

impl Routine {
    /// 接下来到点的时刻，不管它是否暂停。
    pub(crate) fn times(&self) -> impl Iterator<Item = Timestamp> {
        let after = Timestamp::from_millisecond(self.after_ms).unwrap_or(Timestamp::MIN);
        std::iter::successors(self.when.next_after(after), |time| self.when.next_after(*time))
    }

    /// 从现在起才算到点：此前错过的不补。
    fn count_from_now(&mut self) {
        self.after_ms = Timestamp::now().as_millisecond();
    }

    /// 用 `settings` 中给出的替换，从现在起照新的做。
    fn change(&mut self, settings: Settings) -> Result<(), String> {
        let Settings {
            title,
            prompt,
            cron,
            time_zone,
            paused,
        } = settings;
        if cron.is_some() || time_zone.is_some() {
            let When::Every(timetable) = &self.when else {
                return Err("that is done only once: to have it at another time, delete it and call check_back".into());
            };
            let cron = cron.as_deref().unwrap_or(timetable.cron());
            let time_zone = time_zone.as_deref().unwrap_or(timetable.time_zone());
            self.when = When::Every(Timetable::parse(cron, time_zone)?);
        }
        self.title = title.unwrap_or_else(|| self.title.clone());
        self.prompt = prompt.unwrap_or_else(|| self.prompt.clone());
        self.paused = paused.unwrap_or(self.paused);
        self.count_from_now();
        Ok(())
    }

    /// 在 `due` 到点、`now` 开始的那一次。`due` 就是它的 ID：崩溃后重算出同一个时刻，不会开始两次。
    fn trigger(&self, due: Timestamp, now: Timestamp) -> Trigger {
        let shown = |time| self.when.shown(time);
        let late = if shown(now) == shown(due) {
            String::new()
        } else {
            format!(", begun late at {}", shown(now))
        };
        let prompt = format!("{} (due {}{late})\n{}", self.title, shown(due), self.prompt);
        let (prompt, source, kind) = match self.when {
            When::Every(_) => (prompt, format!("routine:{}", self.id), TriggerKind::Standing),
            When::Once(_) => (
                format!("{prompt}\n\n{LOOK_AGAIN}"),
                format!("{CHECK_BACK}:{}:{}", self.in_a_row, self.id),
                TriggerKind::CheckBack,
            ),
        };
        Trigger {
            id: due.as_millisecond().to_string(),
            place: TriggerPlace::Conversation(self.conversation.clone()),
            prompt,
            source,
            kind,
        }
    }
}

impl ChatItem for Routine {
    const WHAT: &'static str = "routine";
    /// 再多就没有人记得它们各自在做什么，而每个都在花钱。
    const MAX_IN_CHAT: usize = 20;

    fn id(&self) -> &str {
        &self.id
    }

    fn chat(&self) -> On<ChatId> {
        self.conversation.chat()
    }
}

/// 新设下的一个，还没有 ID。
struct New {
    title: String,
    prompt: String,
    when: When,
    paused: bool,
    in_a_row: u32,
}

/// 服务端的全部常驻任务（[`ServerConfig::routines`](crate::ServerConfig::routines)）。
/// 程序 `zx-im` 给每个对话的会话几个工具，人让 agent 用它们设下、查看、改动与删除这个聊天里的常驻任务。
pub struct Routines(ChatStore<Routine>);

impl Routines {
    /// 存在 `backlog` 中的常驻任务，它须与服务端的是同一个（[`ServerConfig::backlog`](crate::ServerConfig::backlog)）。
    /// 服务端启动时读出早先设下的。
    pub fn new(backlog: Arc<dyn Backlog>) -> Self {
        Self(ChatStore::new(backlog))
    }

    /// 在 `conversation` 中设下一个常驻任务。错误写给模型看。
    pub(crate) async fn create(&self, conversation: SessionKey, settings: Settings) -> Result<Routine, String> {
        let missing = |what: &str| format!("a new routine needs {what}; to change one, give its id");
        let Settings {
            title: Some(title),
            prompt: Some(prompt),
            cron: Some(cron),
            time_zone: Some(time_zone),
            paused,
        } = settings
        else {
            return Err(missing("title, prompt, cron and timeZone"));
        };
        let timetable = Timetable::parse(&cron, &time_zone)?;
        let new = New {
            title,
            prompt,
            when: When::Every(timetable),
            paused: paused.unwrap_or_default(),
            in_a_row: 0,
        };
        self.keep(conversation, new).await
    }

    /// 在 `conversation` 中约下一次回看。错误写给模型看。
    pub(crate) async fn check_back(&self, conversation: SessionKey, again: CheckBack) -> Result<Routine, String> {
        let CheckBack {
            title,
            prompt,
            once,
            in_a_row,
        } = again;
        if in_a_row > MAX_IN_A_ROW {
            return Err(format!(
                "you looked {MAX_IN_A_ROW} times in a row and nobody has said anything since: answer with how it \
                 stands, and let people decide"
            ));
        }
        let new = New {
            title,
            prompt,
            when: When::Once(once),
            paused: false,
            in_a_row,
        };
        self.keep(conversation, new).await
    }

    /// 在 `conversation` 中设下 `new`，从现在起算到点。
    async fn keep(&self, conversation: SessionKey, new: New) -> Result<Routine, String> {
        let New {
            title,
            prompt,
            when,
            paused,
            in_a_row,
        } = new;
        let chat = conversation.chat();
        let make = |id| Routine {
            id,
            conversation,
            title,
            prompt,
            when,
            paused,
            after_ms: Timestamp::now().as_millisecond(),
            in_a_row,
        };
        self.0.add(&chat, make).await
    }

    /// 按 `settings` 改动聊天 `chat` 里的常驻任务 `id`，返回它改动后的样子。
    pub(crate) async fn change(&self, chat: &On<ChatId>, id: &str, settings: Settings) -> Result<Routine, String> {
        self.0.change(chat, id, |routine| routine.change(settings)).await
    }

    /// 删除聊天 `chat` 里的常驻任务 `id`，返回它原来的样子。进行中的那一次照常做完。
    pub(crate) async fn delete(&self, chat: &On<ChatId>, id: &str) -> Result<Routine, String> {
        self.0.delete(chat, id).await
    }

    /// 聊天 `chat` 里的常驻任务，不管在它的哪个对话里设下。
    pub(crate) async fn in_chat(&self, chat: &On<ChatId>) -> Vec<Routine> {
        self.0.in_chat(chat).await
    }

    /// 早先的进程留在 backlog 里的 `routine`。停机期间错过的，[`run`](Self::run) 合起来补做一次。
    pub(super) async fn load(&self, routine: Routine) {
        self.0.load(routine).await;
    }

    /// 到点时经 `triggers` 开始各常驻任务，直到停机。
    pub(super) async fn run(&self, triggers: Triggers, shared: Arc<Shared>) {
        loop {
            let sleep = match self.begin_due(&triggers, &shared).await {
                // 已经过了的，立即再看一遍。
                Some(next) => Duration::try_from(next.duration_since(Timestamp::now())).unwrap_or_default(),
                None => MAX_SLEEP,
            };
            tokio::select! {
                () = shared.stop.cancelled() => return,
                () = tokio::time::sleep(sleep.min(MAX_SLEEP)) => {}
            }
        }
    }

    /// 开始已经到点的，返回接下来最早到点的时刻。错过了几次的只开始一次：逐次补只是重复。
    async fn begin_due(&self, triggers: &Triggers, shared: &Shared) -> Option<Timestamp> {
        let mut all = self.0.lock().await;
        let mut earliest: Option<Timestamp> = None;
        let mut over = Vec::new();
        for routine in all.values_mut().filter(|routine| !routine.paused) {
            let now = Timestamp::now();
            let mut next = routine.times().next();
            if let Some(due) = next.filter(|due| *due <= now) {
                match triggers.start(routine.trigger(due, now)).await {
                    Ok(Kept::New | Kept::Again) => {}
                    Err(TriggerError::Stopped) => return None,
                    Err(error @ TriggerError::NotKept(_)) => {
                        shared.failed(Some(&routine.conversation), format!("routine {}: {error}", routine.id));
                        continue;
                    }
                }
                routine.after_ms = now.as_millisecond();
                next = routine.times().next();
                if next.is_none() {
                    over.push(routine.id.clone());
                    continue;
                }
                // 没记下时，重启后重算出同一个时刻，认得出已经开始过。
                if let Err(error) = self.0.amend(routine).await {
                    shared.failed(Some(&routine.conversation), error);
                }
            }
            earliest = earliest.into_iter().chain(next).min();
        }
        // 回看只有一次。没去掉的，重启后也认得出已经开始过。
        for id in over {
            if let Err(error) = self.0.retire(&mut all, &id).await {
                shared.failed(None, error);
            }
        }
        earliest
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;
    use zx_ai::faux::FauxProvider;
    use zx_core::Agent;

    use super::*;
    use crate::test_support::{Full, conversation};
    use crate::{MemoryBacklog, ServerConfig, ServerEvent, ServerSink};

    /// 每小时整点在 UTC 的检查。
    fn hourly() -> Settings {
        Settings {
            title: Some("Check".into()),
            prompt: Some("check the cluster".into()),
            cron: Some("0 * * * *".into()),
            time_zone: Some("UTC".into()),
            paused: None,
        }
    }

    fn kept_in(backlog: &Arc<MemoryBacklog>) -> Routines {
        Routines::new(backlog.clone())
    }

    /// 什么都不做的服务端，丢弃它的报告。
    fn shared() -> Shared {
        struct Discard;
        impl ServerSink for Discard {
            fn emit(&self, _event: &ServerEvent) {}
        }
        let provider = Arc::new(FauxProvider::new(Vec::new()));
        let agent = Agent::new(zx_testing::config(provider, Vec::new())).unwrap();
        Shared::new(
            ServerConfig::default(),
            agent,
            Arc::new(Discard),
            CancellationToken::new(),
        )
    }

    /// `backlog` 中的常驻任务，按记录。
    async fn kept(backlog: &MemoryBacklog) -> Vec<Routine> {
        let pending = backlog.pending().await.unwrap();
        pending
            .into_iter()
            .map(|kept| serde_json::from_str(&kept.unwrap().1).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_routine_is_kept_as_it_was_set_up_changed_and_deleted() {
        let backlog = Arc::new(MemoryBacklog::default());
        let routines = kept_in(&backlog);
        let here = conversation("t1");
        let routine = routines.create(here.clone(), hourly()).await.unwrap();
        assert_eq!(kept(&backlog).await[0].id, routine.id);

        let settings = Settings {
            cron: Some("30 9 * * *".into()),
            paused: Some(true),
            ..Settings::default()
        };
        routines.change(&here.chat(), &routine.id, settings).await.unwrap();
        let [changed] = &kept(&backlog).await[..] else {
            panic!("expected one routine")
        };
        // 没有给出的不变。
        assert_eq!(
            (changed.title.as_str(), changed.prompt.as_str(), changed.paused),
            ("Check", "check the cluster", true)
        );
        let When::Every(timetable) = &changed.when else {
            panic!("expected a timetable")
        };
        assert_eq!((timetable.cron(), timetable.time_zone()), ("30 9 * * *", "UTC"));

        routines.delete(&here.chat(), &routine.id).await.unwrap();
        assert!(kept(&backlog).await.is_empty());
        assert!(routines.in_chat(&here.chat()).await.is_empty());
    }

    #[tokio::test]
    async fn a_chat_sees_and_changes_only_its_own_routines() {
        let routines = kept_in(&Arc::default());
        let routine = routines.create(conversation("t1"), hourly()).await.unwrap();
        // 同一个聊天的另一个线程也看得到。
        assert_eq!(routines.in_chat(&conversation("t2").chat()).await.len(), 1);

        let elsewhere = On::new("slack", ChatId("C2".into()));
        assert!(routines.in_chat(&elsewhere).await.is_empty());
        for refused in [
            routines.change(&elsewhere, &routine.id, Settings::default()).await,
            routines.delete(&elsewhere, &routine.id).await,
        ] {
            assert!(refused.unwrap_err().contains("this chat has no routine"));
        }
        assert_eq!(routines.in_chat(&conversation("t1").chat()).await.len(), 1);
    }

    #[tokio::test]
    async fn what_cannot_be_set_up_is_refused_with_the_reason() {
        let routines = kept_in(&Arc::default());
        let without_time_zone = Settings {
            time_zone: None,
            ..hourly()
        };
        let refused = routines.create(conversation("t1"), without_time_zone).await;
        assert!(refused.unwrap_err().contains("needs title, prompt, cron and timeZone"));

        for _ in 0..Routine::MAX_IN_CHAT {
            routines.create(conversation("t1"), hourly()).await.unwrap();
        }
        let refused = routines.create(conversation("t2"), hourly()).await;
        assert!(refused.unwrap_err().contains("has 20 routines already"));

        let refused = Routines::new(Arc::new(Full)).create(conversation("t1"), hourly()).await;
        assert_eq!(refused.unwrap_err(), "cannot keep the routine: no space left on device");
    }

    #[tokio::test]
    async fn a_change_counts_from_now_so_what_was_missed_meanwhile_is_not_made_up_for() {
        let backlog = Arc::new(MemoryBacklog::default());
        let routines = kept_in(&backlog);
        let here = conversation("t1");
        let routine = routines.create(here.clone(), hourly()).await.unwrap();
        let long_paused = Routine {
            paused: true,
            after_ms: 0,
            ..routine
        };
        routines.load(long_paused.clone()).await;
        assert!(long_paused.times().next().unwrap() < Timestamp::now());

        let again = Settings {
            paused: Some(false),
            ..Settings::default()
        };
        let routine = routines.change(&here.chat(), &long_paused.id, again).await.unwrap();

        assert!(routine.times().next().unwrap() > Timestamp::now());
    }

    #[tokio::test]
    async fn the_earliest_time_of_those_not_paused_is_waited_for() {
        let (triggers, _asked) = Triggers::channel(Arc::new(MemoryBacklog::default()));
        triggers.open();
        let routines = kept_in(&Arc::default());
        let shared = shared();
        assert_eq!(routines.begin_due(&triggers, &shared).await, None);
        for (cron, paused) in [("0 0 1 1 *", false), ("*/5 * * * *", true), ("0 * * * *", false)] {
            let settings = Settings {
                cron: Some(cron.into()),
                paused: Some(paused),
                ..hourly()
            };
            routines.create(conversation("t1"), settings).await.unwrap();
        }
        let hourly = Timetable::parse("0 * * * *", "UTC").unwrap();
        let expected = hourly.next_after(Timestamp::now());
        assert_eq!(routines.begin_due(&triggers, &shared).await, expected);
    }

    #[tokio::test]
    async fn what_is_looked_at_again_is_done_once_and_then_gone() {
        let trigger_backlog = Arc::new(MemoryBacklog::default());
        let (triggers, mut asked) = Triggers::channel(trigger_backlog);
        triggers.open();
        let backlog = Arc::new(MemoryBacklog::default());
        let routines = kept_in(&backlog);
        let again = CheckBack {
            title: "payment".into(),
            prompt: "is it running?".into(),
            once: Once::after_minutes(30, "Asia/Shanghai").unwrap(),
            in_a_row: 2,
        };
        let here = conversation("t1");
        let set = routines.check_back(here.clone(), again).await.unwrap();
        // 还没到点。
        let shared = shared();
        assert!(routines.begin_due(&triggers, &shared).await.is_some());
        assert!(asked.try_recv().is_err());
        let again = Settings {
            cron: Some("0 * * * *".into()),
            ..Settings::default()
        };
        let refused = routines.change(&here.chat(), &set.id, again).await;
        assert!(refused.unwrap_err().starts_with("that is done only once"));

        // 停机时错过的，启动后补上。
        let record = serde_json::to_string(&set).unwrap();
        let due = set.times().next().unwrap().as_millisecond().to_string();
        let missed = record.replace(&due, "3600000").replace(&set.after_ms.to_string(), "0");
        routines.load(serde_json::from_str(&missed).unwrap()).await;
        assert_eq!(routines.begin_due(&triggers, &shared).await, None);

        let begun = asked.try_recv().unwrap();
        assert_eq!((begun.kind, begun.id.as_str()), (TriggerKind::CheckBack, "3600000"));
        assert_eq!(begun.source, format!("check_back:2:{}", set.id));
        assert_eq!(checked_in_a_row(&begun.actor()), Some(2));
        let said = "payment (due 1970-01-01 09:00 Asia/Shanghai, begun late at ";
        assert!(begun.prompt.starts_with(said), "{}", begun.prompt);
        assert!(routines.in_chat(&here.chat()).await.is_empty());
        assert!(kept(&backlog).await.is_empty());
    }
}
