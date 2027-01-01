//! 常驻任务（[`Routine`]）：人在对话里设下的、到点就在那里反复做的事；服务端的全部常驻任务（[`Routines`]），
//! 以及按时刻表开始它们。
//!
//! 每个常驻任务是 backlog 里的一个事件，从设下到删除一直待处理，所以重启之后还在。到点时它请求一次触发
//! （[`Trigger::standing`]），此后与别的触发一样：不丢，也不重复。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use zx_util::random::random_u64;

use super::timetable::Timetable;
use super::trigger::{Trigger, TriggerError, TriggerPlace, Triggers};
use super::{SessionKey, Shared, timed};
use crate::{Backlog, ChatId, EventKey, Kept, On};

/// 一个聊天里最多有多少个：再多就没有人记得它们各自在做什么，而每个都在花钱。
const MAX_IN_CHAT: usize = 20;
/// 最多隔多久再看一次钟：机器休眠或校时之后照钟点到点，刚设下或改动的也最多晚这么久。存不下触发时也隔这么久再试。
const MAX_SLEEP: Duration = Duration::from_secs(30);

/// 一个常驻任务。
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
    pub(crate) timetable: Timetable,
    pub(crate) paused: bool,
    /// 下一次到点从这个时刻之后算起，以自 Unix 纪元以来的毫秒数表示：设下、改动或上一次开始的时候。
    after_ms: i64,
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
        std::iter::successors(self.timetable.next_after(after), |time| {
            self.timetable.next_after(*time)
        })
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
            let cron = cron.as_deref().unwrap_or(self.timetable.cron());
            let time_zone = time_zone.as_deref().unwrap_or(self.timetable.time_zone());
            self.timetable = Timetable::parse(cron, time_zone)?;
        }
        self.title = title.unwrap_or_else(|| self.title.clone());
        self.prompt = prompt.unwrap_or_else(|| self.prompt.clone());
        self.paused = paused.unwrap_or(self.paused);
        self.count_from_now();
        Ok(())
    }

    /// 在 `due` 到点、`now` 开始的那一次。`due` 就是它的 ID：崩溃后重算出同一个时刻，不会开始两次。
    fn trigger(&self, due: Timestamp, now: Timestamp) -> Trigger {
        let shown = |time| self.timetable.shown(time);
        let late = if shown(now) == shown(due) {
            String::new()
        } else {
            format!(", begun late at {}", shown(now))
        };
        Trigger {
            id: due.as_millisecond().to_string(),
            place: TriggerPlace::Conversation(self.conversation.clone()),
            prompt: format!("{} (due {}{late})\n{}", self.title, shown(due), self.prompt),
            source: format!("routine:{}", self.id),
            standing: true,
        }
    }

    fn key(&self) -> EventKey {
        let On { platform, id } = self.conversation.chat();
        EventKey {
            platform,
            chat: id,
            event: format!("routine:{}", self.id),
        }
    }

    fn record(&self) -> String {
        serde_json::to_string(self).expect("strings and numbers always encode as JSON")
    }
}

/// 服务端的全部常驻任务（[`ServerConfig::routines`](crate::ServerConfig::routines)）。
/// 程序 `zx-im` 给每个对话的会话几个工具，人让 agent 用它们设下、查看、改动与删除这个聊天里的常驻任务。
pub struct Routines {
    backlog: Arc<dyn Backlog>,
    /// 按 ID。写入 backlog 期间一直锁着，所以两处改动不会互相覆盖。
    all: Mutex<BTreeMap<String, Routine>>,
}

impl Routines {
    /// 存在 `backlog` 中的常驻任务，它须与服务端的是同一个（[`ServerConfig::backlog`](crate::ServerConfig::backlog)）。
    /// 服务端启动时读出早先设下的。
    pub fn new(backlog: Arc<dyn Backlog>) -> Self {
        Self {
            backlog,
            all: Mutex::default(),
        }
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
        let mut all = self.all.lock().await;
        let chat = conversation.chat();
        if in_chat(&all, &chat).count() >= MAX_IN_CHAT {
            return Err(format!(
                "this chat has {MAX_IN_CHAT} routines already; delete one first"
            ));
        }
        let mut routine = Routine {
            id: new_id(&all),
            conversation,
            title,
            prompt,
            timetable,
            paused: paused.unwrap_or_default(),
            after_ms: 0,
        };
        routine.count_from_now();
        let (key, record) = (routine.key(), routine.record());
        match timed("keep the routine", self.backlog.keep(&key, &record)).await? {
            Kept::New => {}
            Kept::Again => return Err("cannot keep the routine: its id is taken; try again".into()),
        }
        all.insert(routine.id.clone(), routine.clone());
        Ok(routine)
    }

    /// 按 `settings` 改动聊天 `chat` 里的常驻任务 `id`，返回它改动后的样子。
    pub(crate) async fn change(&self, chat: &On<ChatId>, id: &str, settings: Settings) -> Result<Routine, String> {
        let mut all = self.all.lock().await;
        let routine = find(&mut all, chat, id)?;
        let mut changed = routine.clone();
        changed.change(settings)?;
        self.amend(&changed).await?;
        *routine = changed.clone();
        Ok(changed)
    }

    /// 删除聊天 `chat` 里的常驻任务 `id`，返回它原来的样子。进行中的那一次照常做完。
    pub(crate) async fn delete(&self, chat: &On<ChatId>, id: &str) -> Result<Routine, String> {
        let mut all = self.all.lock().await;
        let routine = find(&mut all, chat, id)?.clone();
        timed("delete the routine", self.backlog.complete(&routine.key())).await?;
        all.remove(id);
        Ok(routine)
    }

    /// 聊天 `chat` 里的常驻任务，不管在它的哪个对话里设下。
    pub(crate) async fn in_chat(&self, chat: &On<ChatId>) -> Vec<Routine> {
        in_chat(&*self.all.lock().await, chat).cloned().collect()
    }

    /// 存下 `routine` 现在的样子。
    async fn amend(&self, routine: &Routine) -> Result<(), String> {
        let (key, record) = (routine.key(), routine.record());
        let act = format!("keep the change of routine {}", routine.id);
        timed(&act, self.backlog.amend(&key, &record)).await
    }

    /// 早先的进程留在 backlog 里的 `routine`。停机期间错过的，[`run`](Self::run) 合起来补做一次。
    pub(super) async fn load(&self, routine: Routine) {
        self.all.lock().await.insert(routine.id.clone(), routine);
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
        let mut all = self.all.lock().await;
        let mut earliest: Option<Timestamp> = None;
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
                // 没记下时，重启后重算出同一个时刻，认得出已经开始过。
                if let Err(error) = self.amend(routine).await {
                    shared.failed(Some(&routine.conversation), error);
                }
                next = routine.times().next();
            }
            earliest = earliest.into_iter().chain(next).min();
        }
        earliest
    }
}

/// 聊天 `chat` 里的。
fn in_chat<'a>(all: &'a BTreeMap<String, Routine>, chat: &'a On<ChatId>) -> impl Iterator<Item = &'a Routine> {
    all.values().filter(|routine| routine.conversation.chat() == *chat)
}

/// 聊天 `chat` 里的 `id`；别的聊天里的当作没有，错误写给模型看。
fn find<'a>(all: &'a mut BTreeMap<String, Routine>, chat: &On<ChatId>, id: &str) -> Result<&'a mut Routine, String> {
    all.get_mut(id)
        .filter(|routine| routine.conversation.chat() == *chat)
        .ok_or_else(|| format!("this chat has no routine {id:?}; list_routines shows those it has"))
}

/// `all` 中还没有的 ID，短得人能照着打。
fn new_id(all: &BTreeMap<String, Routine>) -> String {
    loop {
        let id = format!("{:06x}", random_u64() >> 40);
        if !all.contains_key(&id) {
            return id;
        }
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
        assert_eq!(
            (changed.timetable.cron(), changed.timetable.time_zone()),
            ("30 9 * * *", "UTC")
        );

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

        for _ in 0..MAX_IN_CHAT {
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
}
