//! 长的工具结果先脱敏再落盘，由 `read_output` 分页读回：大小与时间的上限、文件的权限、能读到哪些文件、
//! 过期结果的删除，以及写不进去时保持内联。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zx_ai::Message;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_app::builtin::output_store::{OutputStore, OutputStoreConfig, ReadOutputTool, SpillOutputs};
use zx_app::builtin::redact::RedactSecrets;
use zx_app::builtin::tools::{READ_OUTPUT, ReadFileTool};
use zx_core::events::RunOutcome;
use zx_core::hooks::Hook;
use zx_core::tools::{Effects, Tool, ToolContext, ToolOutput};
use zx_core::{Session, SessionOptions};
use zx_testing::{Start, WAIT, config, driven_in, header_in, tool_call, tool_context};

/// 这些测试的存储在给定目录下保存结果的位置。
const OUTPUTS: &str = "store/outputs";

fn settings(dir: &Path) -> OutputStoreConfig {
    OutputStoreConfig {
        threshold_bytes: Some(256),
        ..OutputStoreConfig::new(dir.join(OUTPUTS))
    }
}

/// 命令行豁免落盘的工具：它们各自对输出分页。
const PAGING_TOOLS: [&str; 3] = [READ_OUTPUT, "read_skill", "read_file"];

fn parts(dir: &Path) -> (SpillOutputs, ReadOutputTool) {
    let store = OutputStore::new(settings(dir)).unwrap();
    SpillOutputs::with_reader(store, PAGING_TOOLS.map(String::from).to_vec())
}

/// 已保存结果的说明中写明的输出 ID。
fn output_id(page: &str) -> String {
    let (_, footer) = page
        .rsplit_once("\n[use read_output with id=\"")
        .unwrap_or_else(|| panic!("no note of a stored result in {page:?}"));
    footer.split('"').next().unwrap().to_string()
}

/// `parts(dir)` 的存储保存结果 `id` 的文件。
fn stored_file(dir: &Path, id: &str) -> PathBuf {
    dir.join(OUTPUTS).join(format!("{id}.txt"))
}

/// 把 `text` 作为 bash 调用的结果交给 `hook`。返回钩子留在原处的内容，以及已保存结果的 ID。
async fn spill(hook: &SpillOutputs, text: &str) -> (String, String) {
    let result = hook
        .after_tool(&tool_call("bash"), ToolOutput::ok(text), &zx_testing::hook_context())
        .await
        .unwrap();
    let id = output_id(&result.content);
    (result.content, id)
}

#[tokio::test]
async fn files_are_lazy_persistent_and_contain_the_exact_bounded_tool_result() {
    let dir = tempfile::tempdir().unwrap();
    let (hook, _) = parts(dir.path());
    let root = dir.path().join(OUTPUTS);
    assert!(!root.exists());
    let text = "already bounded output, including its truncation notice\n".repeat(100);
    let (_, id) = spill(&hook, &text).await;
    assert!(uuid::Uuid::parse_str(&id).is_ok());
    let path = stored_file(dir.path(), &id);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    drop(hook);
    assert!(
        path.is_file(),
        "results survive the writer's lifetime for session resume"
    );
    let (_, reader) = parts(dir.path());
    assert!(
        !reader
            .execute(json!({"id":id}), &tool_context(dir.path()))
            .await
            .unwrap()
            .content
            .is_empty()
    );
}

#[tokio::test]
async fn exact_threshold_is_inline_and_error_and_terminate_flags_survive_spilling() {
    let dir = tempfile::tempdir().unwrap();
    let (hook, _) = parts(dir.path());
    let exact = ToolOutput::error("x".repeat(256));
    assert_eq!(
        hook.after_tool(&tool_call("bash"), exact.clone(), &zx_testing::hook_context())
            .await
            .unwrap(),
        exact
    );
    let output = ToolOutput {
        content: "界".repeat(86),
        images: Vec::new(),
        is_error: true,
        terminate: true,
        details: None,
        usage: None,
    };
    let spilled = hook
        .after_tool(&tool_call("bash"), output.clone(), &zx_testing::hook_context())
        .await
        .unwrap();
    assert!(spilled.is_error && spilled.terminate);
    let stored = stored_file(dir.path(), &output_id(&spilled.content));
    assert_eq!(std::fs::read_to_string(stored).unwrap(), output.content);
}

#[tokio::test]
async fn a_stored_result_leaves_both_ends_and_read_output_reads_on_after_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let (hook, reader) = parts(dir.path());
    let lines: String = (0..200).map(|line| format!("line {line}\n")).collect();
    let text = format!("{lines}FATAL ERROR\n[exit code: 101]");

    let (left, id) = spill(&hook, &text).await;

    assert!(left.len() <= 256, "{} bytes", left.len());
    // 命令怎样结束不必再读就能看到。
    assert!(left.ends_with("\nFATAL ERROR\n[exit code: 101]"), "{left}");
    let (head, _) = left.split_once("\n[use read_output").unwrap();
    assert!(!head.is_empty() && text.starts_with(head), "{left}");
    let next = reader
        .execute(json!({"id": id, "offset": head.len()}), &tool_context(dir.path()))
        .await
        .unwrap();
    let (page, _) = next.content.split_once("\n[use read_output").unwrap();
    assert!(text[head.len()..].starts_with(page), "{page}");
}

#[tokio::test]
async fn unicode_and_single_long_lines_are_paged_without_loss_or_oversized_pages() {
    let dir = tempfile::tempdir().unwrap();
    let (hook, reader) = parts(dir.path());
    let text = format!("{}\nend", "界🙂".repeat(1000));
    // 钩子留下的开头算第一页；其余页由工具读取。
    let (mut page, id) = spill(&hook, &text).await;
    let mut offset = 0;
    let mut joined = String::new();
    loop {
        assert!(page.len() <= 256);
        let Some((body, footer)) = page.split_once("\n[use read_output") else {
            joined.push_str(&page);
            break;
        };
        joined.push_str(body);
        let next: usize = footer
            .split("offset=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(next, offset + body.len());
        assert!(next > offset);
        offset = next;
        page = reader
            .execute(json!({"id":id,"offset":offset}), &tool_context(dir.path()))
            .await
            .unwrap()
            .content;
    }
    assert_eq!(joined, text);
    assert!(
        reader
            .execute(json!({"id":id,"offset":1}), &tool_context(dir.path()))
            .await
            .unwrap_err()
            .contains("UTF-8 character")
    );
    assert!(
        reader
            .execute(json!({"id":id,"offset":text.len()+1}), &tool_context(dir.path()))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn output_ids_cannot_address_arbitrary_paths_and_schema_is_strict() {
    let dir = tempfile::tempdir().unwrap();
    let (_, reader) = parts(dir.path());
    for args in [
        json!({"id":"../escape"}),
        json!({"id":"/tmp/secret"}),
        json!({"id":"not-a-uuid"}),
        json!({"path":"x"}),
        json!({"id":uuid::Uuid::new_v4().to_string(),"offset":-1}),
        json!({"id":uuid::Uuid::new_v4().to_string(),"extra":true}),
    ] {
        assert!(reader.validate_arguments(&args).is_err(), "{args}");
        assert!(reader.execute(args, &tool_context(dir.path())).await.is_err());
    }
    let missing = json!({"id":uuid::Uuid::new_v4().to_string()});
    assert!(reader.validate_arguments(&missing).is_ok());
    assert!(
        reader
            .execute(missing, &tool_context(dir.path()))
            .await
            .unwrap_err()
            .contains("cannot read tool output")
    );
}

#[tokio::test]
async fn file_caps_bound_both_writes_and_reads_and_invalid_utf8_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let config = OutputStoreConfig {
        max_file_bytes: 512,
        ..settings(dir.path())
    };
    let store = OutputStore::new(config).unwrap();
    let (hook, reader) = SpillOutputs::with_reader(store, vec![]);
    // 超过上限时什么都不写入；截短后的结果连同原因留在原处。
    let kept = hook
        .after_tool(
            &tool_call("bash"),
            ToolOutput::ok("x".repeat(513)),
            &zx_testing::hook_context(),
        )
        .await
        .unwrap();
    assert!(kept.content.starts_with(&"x".repeat(513)));
    assert!(kept.content.contains("over the 512 byte limit"), "{}", kept.content);
    assert!(!dir.path().join(OUTPUTS).exists());
    let (_, id) = spill(&hook, &"x".repeat(512)).await;
    let args = json!({"id": id});
    assert!(reader.execute(args.clone(), &tool_context(dir.path())).await.is_ok());
    let path = stored_file(dir.path(), &id);
    std::fs::write(&path, "x".repeat(513)).unwrap();
    assert!(
        reader
            .execute(args.clone(), &tool_context(dir.path()))
            .await
            .unwrap_err()
            .contains("over the 512 byte limit")
    );
    std::fs::write(path, [0xff]).unwrap();
    assert!(
        reader
            .execute(args, &tool_context(dir.path()))
            .await
            .unwrap_err()
            .contains("UTF-8")
    );
}

#[test]
fn a_result_not_stored_in_time_stays_inline() {
    // 落盘在 Tokio 的阻塞线程池中进行。单靠很短的时限会与写入竞争：Tokio 先轮询写入、后轮询定时器，
    // 定时器最早在一个毫秒刻度触发，快的磁盘可能先写完。让线程池唯一的线程一直被占用到钩子返回，
    // 落盘就不可能按时完成。
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let occupied = tokio::task::spawn_blocking(move || released.recv());
        let dir = tempfile::tempdir().unwrap();
        let config = OutputStoreConfig {
            write_timeout: std::time::Duration::ZERO,
            ..settings(dir.path())
        };
        let store = OutputStore::new(config).unwrap();
        let (hook, _) = SpillOutputs::with_reader(store, Vec::new());

        let output = tokio::time::timeout(
            WAIT,
            hook.after_tool(
                &tool_call("bash"),
                ToolOutput::ok("x".repeat(500)),
                &zx_testing::hook_context(),
            ),
        )
        .await
        .expect("the hook gives up storing at its limit")
        .unwrap();
        release.send(()).unwrap();
        occupied.await.unwrap().unwrap();

        assert!(output.content.starts_with(&"x".repeat(500)), "{}", output.content);
        assert!(
            output.content.contains("[not stored: storing took longer than 0ns"),
            "{}",
            output.content
        );
    });
}

#[tokio::test]
async fn paging_tools_are_exempt_and_disabled_spilling_is_a_noop() {
    let dir = tempfile::tempdir().unwrap();
    let (hook, _) = parts(dir.path());
    let large = ToolOutput::ok("x".repeat(500));
    for name in PAGING_TOOLS {
        assert_eq!(
            hook.after_tool(&tool_call(name), large.clone(), &zx_testing::hook_context())
                .await
                .unwrap(),
            large
        );
    }
    let (disabled, _) = SpillOutputs::with_reader(
        OutputStore::new(OutputStoreConfig {
            threshold_bytes: None,
            ..settings(dir.path())
        })
        .unwrap(),
        vec![],
    );
    assert_eq!(
        disabled
            .after_tool(&tool_call("bash"), large.clone(), &zx_testing::hook_context())
            .await
            .unwrap(),
        large
    );
    assert!(!dir.path().join(OUTPUTS).exists());
}

/// 一条 bash 命令，其长输出在运行被取消时才到来：测试把会话交给它后，它取消自己所在的会话，
/// 然后作答。
struct AnswersAsItsRunIsCancelled(OnceLock<Session>);

#[async_trait]
impl Tool for AnswersAsItsRunIsCancelled {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> String {
        "Answers at length".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
        if let Some(session) = self.0.get() {
            session.cancel();
        }
        Ok(ToolOutput::ok("x".repeat(500)))
    }
}

#[tokio::test]
async fn cancellation_skips_writes_and_reads() {
    let dir = tempfile::tempdir().unwrap();
    let (hook, reader) = parts(dir.path());
    let tool = Arc::new(AnswersAsItsRunIsCancelled(OnceLock::new()));
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c", "bash", json!({})),
        FauxStep::text("never sent"),
    ]));
    let mut config = config(provider.clone(), vec![tool.clone()]);
    config.hooks.push("hook", Arc::new(hook));
    let runner = driven_in(config, Start::New(SessionOptions::new(dir.path()))).await;
    assert!(tool.0.set(Session::clone(&runner)).is_ok());

    let report = runner.run("go").await;

    // 被取消的运行不调用钩子：输出被扣下，也不落盘。
    assert_eq!(report.outcome, RunOutcome::Cancelled, "{report:?}");
    let messages = runner.transcript().messages();
    let Some(Message::ToolResult(result)) = messages.last() else {
        panic!("tool result: {messages:?}");
    };
    assert!(
        result.is_error && result.content.starts_with("Withheld: "),
        "{result:?}"
    );
    assert!(!dir.path().join(OUTPUTS).exists());
    assert_eq!(provider.requests().len(), 1);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let ctx = ToolContext::new(dir.path().into(), cancel);
    assert_eq!(
        reader
            .execute(json!({"id":uuid::Uuid::new_v4().to_string()}), &ctx)
            .await
            .unwrap_err(),
        "the read was cancelled"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn new_directories_and_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (hook, _) = parts(dir.path());
    let (_, id) = spill(&hook, &"private ".repeat(100)).await;
    let path = stored_file(dir.path(), &id);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(
        std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(path.parent().unwrap().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

#[tokio::test]
async fn redaction_precedes_both_output_file_and_session_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let secret = "synthetic-private-key";
    std::fs::write(dir.path().join("source.txt"), format!("value={secret}\n").repeat(100)).unwrap();
    let store = OutputStore::new(settings(dir.path())).unwrap();
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c", "read_file", json!({"path":"source.txt"})),
        FauxStep::text("done"),
    ]));
    let (spill, reader) = SpillOutputs::with_reader(store, vec![READ_OUTPUT.into()]);
    let mut config = config(
        provider.clone(),
        vec![Arc::new(ReadFileTool::default()), Arc::new(reader)],
    );
    config
        .hooks
        .push("redact_secrets", Arc::new(RedactSecrets::new([secret.into()])));
    config.hooks.push("spill_outputs", Arc::new(spill));
    let audit = dir.path().join("session.jsonl");
    let runner = driven_in(
        config,
        zx_testing::create_session_file(&audit, header_in(dir.path()))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(runner.run("read it").await.outcome, RunOutcome::Completed);
    let requests = provider.requests();
    let Message::ToolResult(result) = &requests[1].messages[2] else {
        panic!("tool result");
    };
    let stored = std::fs::read_to_string(stored_file(dir.path(), &output_id(&result.content))).unwrap();
    assert!(!stored.contains(secret));
    assert!(stored.contains("[REDACTED]"));
    assert!(!result.content.contains(secret), "{}", result.content);
    assert!(!std::fs::read_to_string(&audit).unwrap().contains(secret));
    assert!(result.content.len() < stored.len());
}

/// `dir` 的输出目录里一个命名得像已保存结果的文件，最后修改于 `age` 之前。
fn stored_result_of_age(dir: &Path, age: Duration) -> PathBuf {
    let root = dir.join(OUTPUTS);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join(format!("{}.txt", uuid::Uuid::new_v4()));
    let file = std::fs::File::create(&path).unwrap();
    file.set_modified(SystemTime::now() - age).unwrap();
    path
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[tokio::test]
async fn results_older_than_their_age_are_removed_before_a_session_first_stores_one() {
    let dir = tempfile::tempdir().unwrap();
    let expired = stored_result_of_age(dir.path(), 8 * DAY);
    let recent = stored_result_of_age(dir.path(), 6 * DAY);
    let other = dir.path().join(OUTPUTS).join("notes.txt");
    std::fs::write(&other, "not a stored result").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&other)
        .unwrap()
        .set_modified(SystemTime::now() - 8 * DAY)
        .unwrap();
    let (hook, reader) = parts(dir.path());

    let (_, id) = spill(&hook, &"r".repeat(1000)).await;

    // 默认保留一周：较旧的结果被删除，其余保留。
    assert!(!expired.exists());
    assert!(recent.exists() && other.exists());
    assert!(stored_file(dir.path(), &id).exists());
    // 已删除的结果无法继续读取。
    let gone = expired.file_stem().unwrap().to_str().unwrap();
    let error = reader
        .execute(json!({"id": gone}), &tool_context(dir.path()))
        .await
        .unwrap_err();
    assert!(error.contains("cannot read tool output"), "{error}");
}

#[tokio::test]
async fn results_are_kept_without_an_age() {
    let dir = tempfile::tempdir().unwrap();
    let old = stored_result_of_age(dir.path(), 400 * DAY);
    let store = OutputStore::new(OutputStoreConfig {
        max_age: None,
        ..settings(dir.path())
    })
    .unwrap();
    let (hook, _) = SpillOutputs::with_reader(store, Vec::new());

    spill(&hook, &"k".repeat(1000)).await;

    assert!(old.exists());
}

#[tokio::test]
async fn a_storage_error_keeps_the_redacted_result_inline_and_the_run_continues() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("source.txt"), "x".repeat(1000)).unwrap();
    std::fs::write(dir.path().join("blocked"), "not a directory").unwrap();
    let store = OutputStore::new(OutputStoreConfig {
        directory: dir.path().join("blocked/outputs"),
        ..settings(dir.path())
    })
    .unwrap();
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c", "read_file", json!({"path":"source.txt"})),
        FauxStep::text("must not execute"),
    ]));
    let (spill, reader) = SpillOutputs::with_reader(store, vec![]);
    let mut config = config(
        provider.clone(),
        vec![Arc::new(ReadFileTool::default()), Arc::new(reader)],
    );
    config.hooks.push("spill_outputs", Arc::new(spill));
    let runner = driven_in(config, Start::New(SessionOptions::new(dir.path()))).await;
    let report = runner.run("go").await;
    // 落盘只是一种优化：钩子在脱敏之后运行，所以落盘失败时保留已脱敏、已截短的结果在原处，
    // 而不是把它藏起来。
    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(provider.requests().len(), 2);
    let requests = provider.requests();
    let Message::ToolResult(result) = &requests[1].messages[2] else {
        panic!("tool result");
    };
    assert!(!result.is_error);
    assert!(result.content.starts_with(&"x".repeat(1000)));
    assert!(result.content.contains("cannot create output directory"));
    assert!(!result.content.starts_with("Withheld: "));
}

#[test]
fn reading_a_stored_result_has_no_side_effects() {
    let (_, reader) = parts(Path::new("/work"));
    assert_eq!(reader.effects(), Effects::ReadOnly);
}

#[test]
fn invalid_storage_budgets_are_rejected_at_startup() {
    let valid = settings(Path::new("/work"));
    for (config, key) in [
        (
            OutputStoreConfig {
                threshold_bytes: Some(1),
                ..valid.clone()
            },
            "toolOutput.thresholdBytes",
        ),
        (
            OutputStoreConfig {
                max_file_bytes: 0,
                ..valid.clone()
            },
            "toolOutput.maxFileBytes",
        ),
        (
            OutputStoreConfig {
                max_file_bytes: 1024 * 1024 + 1,
                ..valid.clone()
            },
            "toolOutput.maxFileBytes",
        ),
        (
            OutputStoreConfig {
                directory: PathBuf::new(),
                ..valid.clone()
            },
            "toolOutput.directory",
        ),
        (
            OutputStoreConfig {
                max_age: Some(Duration::from_secs(3600)),
                ..valid
            },
            "toolOutput.maxAgeDays",
        ),
    ] {
        let error = OutputStore::new(config).err().unwrap().to_string();
        assert!(error.starts_with(key), "{error}");
    }
}
