//! 调度器：im.toml 的每个定时任务按固定间隔向服务端请求开始它的对话。

use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::{Trigger, Triggers};

/// 每过一个间隔，就为 `schedules` 中的每个触发向 `triggers` 发出请求，第一次在启动后一个间隔时，
/// 直到 `cancel` 或服务端不再运行。服务端让上一个请求等待期间过去的间隔会被跳过，不补发。
pub(super) async fn run(schedules: Vec<(Duration, Trigger)>, triggers: Triggers, cancel: CancellationToken) {
    let schedules = schedules
        .into_iter()
        .map(|(every, trigger)| tick(every, trigger, triggers.clone(), cancel.clone()));
    futures::future::join_all(schedules).await;
}

/// 一个定时任务：每隔 `every` 请求一次 `trigger`。
async fn tick(every: Duration, trigger: Trigger, triggers: Triggers, cancel: CancellationToken) {
    let mut interval = tokio::time::interval_at(Instant::now() + every, every);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = interval.tick() => {
                if !triggers.start(trigger.clone()).await {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChatId;

    /// 对不失败的测试足够长，只有测试失败时才会走到。
    const WAIT: Duration = Duration::from_secs(10);

    fn trigger(name: &str) -> Trigger {
        Trigger {
            platform: "slack".into(),
            chat: ChatId("C1".into()),
            title: name.into(),
            prompt: "look around".into(),
            source: format!("schedule:{name}"),
        }
    }

    #[tokio::test]
    async fn each_schedule_asks_for_its_trigger_every_interval_until_cancelled() {
        let (triggers, mut asked) = Triggers::channel();
        let cancel = CancellationToken::new();
        let schedules = vec![
            (Duration::from_millis(20), trigger("often")),
            (Duration::from_secs(3600), trigger("hourly")),
        ];
        let running = tokio::spawn(run(schedules, triggers, cancel.clone()));
        for _ in 0..2 {
            let next = tokio::time::timeout(WAIT, asked.recv()).await.unwrap();
            assert_eq!(next, Some(trigger("often")));
        }
        cancel.cancel();
        tokio::time::timeout(WAIT, running).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn schedules_end_once_the_server_no_longer_takes_triggers() {
        let (triggers, asked) = Triggers::channel();
        drop(asked);
        let schedules = vec![(Duration::from_millis(10), trigger("often"))];
        let running = tokio::spawn(run(schedules, triggers, CancellationToken::new()));
        tokio::time::timeout(WAIT, running).await.unwrap().unwrap();
    }
}
