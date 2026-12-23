//! 每个文件一次只进行一个改动，这样同一批中的两个调用不会互相覆盖对方的编辑（pi:
//! coding-agent/src/core/tools/file-mutation-queue.ts）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::OwnedMutexGuard;
use zx_core::tools::ToolContext;

use crate::builtin::executor::Executor;
use crate::builtin::sync::lock;

/// 在共用它的工具之间串行化对每个文件的改动，例如一个进程的所有会话：宿主把同一个队列交给它们全部。
/// 对不同文件的改动同时进行。
#[derive(Default)]
pub struct FileMutationQueue {
    /// 每个正在改动的文件一把锁。由等待它的调用共享（`Arc`）；映射表只持有它的弱引用，
    /// 所以最后一个持有者离开时锁也随之释放。
    locks: Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>,
}

impl FileMutationQueue {
    /// 等待轮到改动 `path`。通过符号链接或 `..` 指向同一文件的路径共用一个轮次；对尚不存在的文件，
    /// 改为解析其所在目录。轮次持续到返回的 guard 被释放为止。
    pub async fn turn(&self, path: &Path) -> OwnedMutexGuard<()> {
        let key = canonical(path).await;
        let file_lock = {
            let mut locks = lock(&self.locks);
            locks.retain(|_, held| held.strong_count() > 0);
            match locks.get(&key).and_then(Weak::upgrade) {
                Some(existing) => existing,
                None => {
                    let created = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(key, Arc::downgrade(&created));
                    created
                }
            }
        };
        file_lock.lock_owned().await
    }
}

/// 被取消的写入或编辑所报的错误：取消总是发生在写入之前，
/// 因为已经开始的写入会进行到底（[`write_locked`]）。
pub(super) const CHANGE_CANCELLED: &str = "the change was cancelled before it was written, so the file is unchanged";

/// 在文件的轮次 `turn` 中把 `contents` 写入 `path`，除非调用在此之前已被取消：
/// 写入前最后检查一次令牌，因为已开始的写入在自己的任务里做完，即使这个调用期间被丢弃也一样，
/// 这样不会留下空的或被截断的文件。轮次随写入转移：被取消的调用方既不能中断写入，
/// 也不能让下一个改动在写入完成前读取文件。
pub(super) async fn write_locked(
    ctx: &ToolContext,
    executor: Arc<dyn Executor>,
    path: PathBuf,
    contents: Vec<u8>,
    turn: OwnedMutexGuard<()>,
) -> Result<(), String> {
    if ctx.cancel.is_cancelled() {
        return Err(CHANGE_CANCELLED.into());
    }
    // 丢弃时不中止：锁必须与执行环境实际的写入存续得一样久。
    tokio::spawn(async move {
        let _turn = turn;
        executor.write_file(&path, contents).await
    })
    .await
    .map_err(|error| format!("file mutation did not finish: {error}"))?
}

/// `path` 的真实路径；文件尚不存在时，为其所在目录的真实路径拼上文件名；两者都解析不了时为 `path`
/// 本身。
async fn canonical(path: &Path) -> PathBuf {
    if let Ok(real) = tokio::fs::canonicalize(path).await {
        return real;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(real) = tokio::fs::canonicalize(parent).await
    {
        return real.join(name);
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_same_file_waits_and_another_file_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let queue = FileMutationQueue::default();
        let first = queue.turn(&dir.path().join("a.txt")).await;
        // 同一个尚不存在的文件的另一种写法。
        let same = dir.path().join(".").join("a.txt");
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(50), queue.turn(&same)).await;
        assert!(waiting.is_err(), "the second change must wait");
        let other =
            tokio::time::timeout(std::time::Duration::from_secs(5), queue.turn(&dir.path().join("b.txt"))).await;
        assert!(other.is_ok(), "another file must not wait");
        drop(first);
        let after = tokio::time::timeout(std::time::Duration::from_secs(5), queue.turn(&same)).await;
        assert!(after.is_ok(), "the turn passes when the first change ends");
    }

    #[tokio::test]
    async fn finished_turns_leave_no_lock_behind() {
        let dir = tempfile::tempdir().unwrap();
        let queue = FileMutationQueue::default();
        for name in ["a", "b", "c"] {
            drop(queue.turn(&dir.path().join(name)).await);
        }
        drop(queue.turn(&dir.path().join("d")).await);
        assert!(lock(&queue.locks).len() <= 1);
    }
}
