//! 调度器：im.toml 的每个定时任务按固定间隔向服务端请求开始它的对话。

use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior};
use zx_util::time::now_ms;

use super::log;
use crate::{ChatId, On, Trigger, TriggerError, TriggerPlace, Triggers};

/// 一个定时任务：每隔 `every` 在 `chat` 开一个线程，在其中提出 `prompt`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Schedule {
    pub(super) every: Duration,
    pub(super) chat: On<ChatId>,
    pub(super) title: String,
    pub(super) prompt: String,
    pub(super) source: String,
}

impl Schedule {
    /// 在 `due_ms`（自 Unix 纪元以来的毫秒数）到点的触发。到点的时刻就是它的 ID：每次到点开始一次。
    fn trigger(&self, due_ms: u64) -> Trigger {
        Trigger {
            id: due_ms.to_string(),
            place: TriggerPlace::NewThread {
                chat: self.chat.clone(),
                title: self.title.clone(),
            },
            prompt: self.prompt.clone(),
            source: self.source.clone(),
            standing: false,
        }
    }
}

/// 每过一个间隔，就为 `schedules` 中的每个任务向 `triggers` 请求一次，第一次在启动后一个间隔时，
/// 直到服务端不再运行。服务端让上一个请求等待期间过去的间隔会被跳过，不补发。
pub(super) async fn run(schedules: Vec<Schedule>, triggers: Triggers) {
    let schedules = schedules.into_iter().map(|schedule| tick(schedule, triggers.clone()));
    futures::future::join_all(schedules).await;
}

/// 一个定时任务：每隔它的间隔请求一次。存不下的那次报告给运维人员，到下个间隔再请求。
async fn tick(schedule: Schedule, triggers: Triggers) {
    let every = schedule.every;
    let mut interval = tokio::time::interval_at(Instant::now() + every, every);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        match triggers.start(schedule.trigger(now_ms())).await {
            Ok(_) => {}
            Err(TriggerError::Stopped) => return,
            Err(error @ TriggerError::NotKept(_)) => log::failed(&format!("{}: {error}", schedule.source)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::MemoryBacklog;

    /// 对不失败的测试足够长，只有测试失败时才会走到。
    const WAIT: Duration = Duration::from_secs(10);

    fn schedule(name: &str, every: Duration) -> Schedule {
        Schedule {
            every,
            chat: On::new("slack", ChatId("C1".into())),
            title: name.into(),
            prompt: "look around".into(),
            source: format!("schedule:{name}"),
        }
    }

    #[tokio::test]
    async fn each_schedule_asks_for_its_trigger_every_interval() {
        let (triggers, mut asked) = Triggers::channel(Arc::new(MemoryBacklog::default()));
        triggers.open();
        let schedules = vec![
            schedule("often", Duration::from_millis(20)),
            schedule("hourly", Duration::from_secs(3600)),
        ];
        let _running = tokio::spawn(run(schedules, triggers));
        let mut ids = Vec::new();
        for _ in 0..2 {
            let next = tokio::time::timeout(WAIT, asked.recv()).await.unwrap().unwrap();
            assert_eq!(next.source, "schedule:often");
            ids.push(next.id);
        }
        // 每次到点是另一次触发，不会被当作重复的。
        assert_ne!(ids[0], ids[1]);
    }

    #[tokio::test]
    async fn schedules_end_once_the_server_no_longer_takes_triggers() {
        let (triggers, asked) = Triggers::channel(Arc::new(MemoryBacklog::default()));
        drop(asked);
        let schedules = vec![schedule("often", Duration::from_millis(10))];
        let running = tokio::spawn(run(schedules, triggers));
        tokio::time::timeout(WAIT, running).await.unwrap().unwrap();
    }
}
