//! 同步：从中毒中恢复的锁，以及所有者被丢弃时中止的任务。

use std::sync::{Mutex, MutexGuard};

use tokio::task::JoinHandle;

/// 归某个操作所有的后台任务。丢弃普通的 JoinHandle 只会让任务脱离；这些任务则必须在它们的运行或工具
/// future 被丢弃时停止。
pub struct AbortOnDrop<T>(pub JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 锁住 `mutex`；之前的持有者 panic 过时恢复其中的数据。
///
/// 中毒只记录有持有者 panic 过。工作区里每个临界区都是单个操作（push、take、赋值）或中途不会 panic
/// 的追加，数据不会停在更新了一半的状态，可以继续安全使用。可能留下部分状态的临界区不要用这个辅助。
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn lock_recovers_a_poisoned_mutex() {
        let mutex = Arc::new(Mutex::new(1));
        let shared = mutex.clone();
        // 这里直接 `.lock()`，因为测试要制造的正是中毒。
        let panicked = std::thread::spawn(move || {
            let _guard = shared.lock().unwrap();
            panic!("poison the mutex");
        })
        .join();

        assert!(panicked.is_err() && mutex.is_poisoned());
        assert_eq!(*lock(&mutex), 1);
    }
}
