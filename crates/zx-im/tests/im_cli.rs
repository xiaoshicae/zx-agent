//! 程序 `zx-im`，对接假 Slack 与假模型：
//!
//! - 配置错误，与开始服务前的检查和 MCP 服务器；
//! - 完整的流程：@ 机器人、审批卡片及其点击、隐藏与脱敏的 Slack token、会话文件、操作日志、停机，
//!   以及 SIGHUP 重读名单；
//! - 被杀后的重启：状态消息被替换，尚未处理的消息得到回答；
//! - 聊天自己的 agent，两个进程的 agent 在一个线程里互相移交工作，
//!   两个线程各在自己的 git worktree 里改同一个仓库；
//! - 会话存在 Postgres 时的重启与两个副本的主备，没有 `ZX_TEST_POSTGRES_URL` 时跳过。

#[cfg(unix)]
#[path = "common/git.rs"]
mod git;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use zx_testing::fake_mcp::{Era, FakeMcp, tool};
use zx_testing::fake_slack::{Answer, ApiCall, FakeSlack, Socket};
use zx_testing::mock_server::{MockServer, Reply};
use zx_testing::program::{self, Home, fake_model_config, write_agent};
use zx_testing::{WAIT, json_lines, stderr, stdout};

/// config.toml 中为假模型的 API key 指定的变量。
const KEY_VAR: &str = "ZX_IM_CLI_TEST_KEY";
const APP_TOKEN: &str = "xapp-1-im-test-token";
const BOT_TOKEN: &str = "xoxb-im-test-token";

/// `[feishu]` 段缺少密钥时的错误：不含该平台的构建直接拒绝这一段。
#[cfg(feature = "feishu")]
const FEISHU_SECRET_UNSET: &str = "[feishu]: appSecret: names ${FEISHU_APP_SECRET}, which is not set";
#[cfg(not(feature = "feishu"))]
const FEISHU_SECRET_UNSET: &str = "this build of zx-im has no such platform";

/// `[feishu]` 中不是 URL 的地址设置，各附指出其键名的错误；不含该平台的构建从不读取它们，为空。
#[cfg(feature = "feishu")]
const FEISHU_ADDRESSES: &[(&str, &str)] = &[
    (
        "apiBase = \"example.com\"",
        "[feishu]: configuration error: apiBase is not a URL",
    ),
    (
        "tokenUrl = \"example.com/token\"",
        "[feishu]: configuration error: tokenUrl is not a URL",
    ),
];
#[cfg(not(feature = "feishu"))]
const FEISHU_ADDRESSES: &[(&str, &str)] = &[];

/// 平台凭据的默认变量；除了 [`program::command`] 不传的变量，`zx-im` 还会读这些变量。
const PLATFORM_CREDENTIALS: [&str; 4] = [
    "SLACK_APP_TOKEN",
    "SLACK_BOT_TOKEN",
    "FEISHU_APP_ID",
    "FEISHU_APP_SECRET",
];

/// 编译出的 `zx-im`，以 `home` 为 zx-agent 主目录在 `cwd` 中启动，像 [`program::command`]
/// 启动程序那样与开发者的环境隔开，也不带开发者的平台凭据。
fn zx_im_in(cwd: &Path, home: Home<'_>) -> Command {
    let mut command = program::command(Path::new(env!("CARGO_BIN_EXE_zx-im")), cwd, home);
    for name in PLATFORM_CREDENTIALS {
        command.env_remove(name);
    }
    command
}

/// 在 `dir` 中以 `config` 运行、对接 `model` 的 `zx-im`；设好了 Slack token，`dir` 中的 zx-agent
/// 主目录有一个不重试的 config.toml。
fn im(dir: &Path, config: &Path, model: &str) -> Command {
    let home = dir.join(".zx-agent-home");
    program::write_config(&home, &fake_model_config(KEY_VAR, "", ""));
    let mut command = zx_im_in(dir, Home::Agent(&home));
    command
        .args(["--config", config.to_str().unwrap(), "--model", "mock"])
        .env("ZX_BASE_URL", model)
        .env("SLACK_APP_TOKEN", APP_TOKEN)
        .env("SLACK_BOT_TOKEN", BOT_TOKEN)
        .env("FEISHU_APP_ID", "cli_test")
        .env("FEISHU_APP_SECRET", "secret-test");
    command
}

/// `sessions` 下唯一一个会话文件的内容。
fn only_session(sessions: &Path) -> String {
    let files: Vec<_> = std::fs::read_dir(sessions)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .flat_map(|directory| program::session_files(&directory))
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    std::fs::read_to_string(&files[0]).unwrap()
}

/// 操作日志 `log` 中第一行 `type` 为 `kind` 的记录。
fn logged<'a>(log: &'a [Value], kind: &str) -> &'a Value {
    log.iter()
        .find(|line| line["type"] == kind)
        .unwrap_or_else(|| panic!("no {kind} line in {log:?}"))
}

fn write_im_config(dir: &Path, text: &str) -> PathBuf {
    let path = dir.join("im.toml");
    std::fs::write(&path, text).unwrap();
    path
}

const VALID: &str = r#"
[slack]

[access]
chats = ["slack:C1"]
approvers = ["slack:U2"]

[sessions]
dir = "sessions"
"#;

/// 一个 Socket Mode 信封：用户 U1 在 C1 中用消息 `ts` @ 机器人。
fn mention(envelope: &str, ts: &str, text: &str) -> Value {
    json!({
        "envelope_id": envelope,
        "type": "events_api",
        "payload": {"type": "event_callback", "event_id": format!("Ev-{envelope}"), "event": {
            "type": "app_mention", "user": "U1", "text": format!("<@UBOT> {text}"), "ts": ts, "channel": "C1"
        }},
    })
}

#[tokio::test]
async fn configuration_errors_are_reported_before_serving() {
    let cases: [(&str, &[&str], Option<&str>, &str); 8] = [
        (
            "[slack]\n[sessions]\ndir = \"s\"\n",
            &[],
            None,
            "missing field `access`",
        ),
        (
            VALID,
            &[],
            Some("SLACK_APP_TOKEN"),
            "[slack]: appToken: names ${SLACK_APP_TOKEN}, which is not set",
        ),
        (
            "[feishu]\n[access]\nchats = []\n[sessions]\ndir = \"s\"\n",
            &[],
            Some("FEISHU_APP_SECRET"),
            FEISHU_SECRET_UNSET,
        ),
        (
            "[access]\nchats = []\n[sessions]\ndir = \"s\"\n",
            &[],
            None,
            "no IM platform is configured",
        ),
        (
            "[slack]\n[access]\nchats = [\"teams:C1\"]\n[sessions]\ndir = \"s\"\n",
            &[],
            None,
            "which is not configured",
        ),
        (
            VALID,
            &["--session", "x.jsonl"],
            None,
            "unexpected argument '--session'",
        ),
        (
            "[slack]\ntoken = \"x\"\n[access]\nchats = []\n[sessions]\ndir = \"s\"\n",
            &[],
            None,
            "unknown field `token`",
        ),
        (
            "[slack]\n[access]\nchats = []\n[sessions]\ndir = \"s\"\n[replies]\ngreeting = \"hi\"\n",
            &[],
            None,
            "unknown field `greeting`",
        ),
    ];
    for (config, extra, unset, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = write_im_config(dir.path(), config);
        let mut command = im(dir.path(), &path, "http://127.0.0.1:9/v1");
        command.args(extra);
        if let Some(variable) = unset {
            command.env_remove(variable);
        }
        let output = command.output().await.unwrap();
        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{config}: {stderr}");
        assert!(stderr.contains(expected), "{config}: expected {expected:?} in {stderr}");
        // 每个错误都在创建会话目录之前出现；zx-agent 主目录是测试自己的。
        let mut created: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        created.sort();
        assert_eq!(created, [".zx-agent-home", "im.toml"], "{config}");
    }
}

#[tokio::test]
async fn a_platform_address_that_is_not_a_url_is_reported_by_its_key_before_serving() {
    let slack = [(
        "slack",
        "apiBase = \"example.com/api\"",
        "[slack]: configuration error: apiBase is not a URL",
    )];
    let feishu = FEISHU_ADDRESSES
        .iter()
        .map(|(setting, expected)| ("feishu", *setting, *expected));
    for (platform, setting, expected) in slack.into_iter().chain(feishu) {
        let config = format!("[{platform}]\n{setting}\n[access]\nchats = []\n[sessions]\ndir = \"s\"\n");
        let dir = tempfile::tempdir().unwrap();
        let path = write_im_config(dir.path(), &config);
        let mut command = im(dir.path(), &path, "http://127.0.0.1:9/v1");
        command.kill_on_drop(true);
        // 只有程序开始服务时等待才结束，期间反复尝试连接该地址。
        let output = tokio::time::timeout(WAIT, command.output())
            .await
            .unwrap_or_else(|_| panic!("{config}: zx-im went on to serve"))
            .unwrap();
        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{config}: {stderr}");
        assert!(stderr.contains(expected), "{config}: expected {expected:?} in {stderr}");
        assert!(
            !dir.path().join("s").exists(),
            "{config}: the session directory was created"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn im_answers_a_mention_with_an_approved_command_that_cannot_see_the_slack_tokens() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("token.txt"), format!("{BOT_TOKEN}\n")).unwrap();
    let command = "echo app=$SLACK_APP_TOKEN bot=$SLACK_BOT_TOKEN; cat token.txt";
    let model = MockServer::start(vec![Reply::bash("c1", command), Reply::text("done")]).await;
    let mut slack = FakeSlack::start().await;
    let config = write_im_config(
        dir.path(),
        &format!("{VALID}\n[limits]\nidleSecs = 600\n")
            .replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base)),
    );
    let child = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut socket = slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "run it")).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));

    // 先是状态消息，然后是审批卡片，都在 @ 机器人的消息所在线程里。
    let posts = slack.wait_for("chat.postMessage", 2).await;
    assert_eq!(posts[0].body["thread_ts"], json!("1700000001.000100"));
    let card = &posts[1].body;
    let approval = card["blocks"][1]["elements"][0]["value"].as_str().unwrap().to_string();
    socket
        .send(json!({
            "envelope_id": "i1",
            "type": "interactive",
            "payload": {
                "type": "block_actions",
                "user": {"id": "U2"},
                "channel": {"id": "C1"},
                // 这里没有线程：卡片按钮的值带着它。
                "message": {"ts": "1700000000.000002"},
                "actions": [{"action_id": "zx_allow_once", "value": approval, "type": "button"}],
            },
        }))
        .await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "i1"}));

    // 审批卡片显示谁批准了；回答在它下面，状态卡片收起。
    let updates = slack.wait_for("chat.update", 2).await;
    let texts: Vec<&str> = updates.iter().filter_map(|call| call.body["text"].as_str()).collect();
    assert!(texts.contains(&"Allowed (<@U2>)"), "{texts:?}");
    assert!(texts.iter().any(|text| text.starts_with("Done · ")), "{texts:?}");
    let posts = slack.wait_for("chat.postMessage", 3).await;
    assert_eq!(
        (&posts[2].body["text"], &posts[2].body["thread_ts"]),
        (&json!("done"), &json!("1700000001.000100"))
    );

    // 命令运行时没有这些 token，它读到的 token 已被脱敏。
    model.wait_for_requests(2).await;
    let result = model.requests()[1].body["messages"].to_string();
    assert!(result.contains("app= bot="), "{result}");
    assert!(result.contains("[REDACTED]"), "{result}");
    assert!(!result.contains(APP_TOKEN) && !result.contains(BOT_TOKEN), "{result}");

    // 无论文件叫什么，会话的标签都说明它是哪个对话。
    let recorded = only_session(&dir.path().join("sessions"));
    let header: Value = serde_json::from_str(recorded.lines().next().unwrap()).unwrap();
    assert_eq!(
        header["labels"],
        json!({"im.chat": "C1", "im.platform": "slack", "im.thread": "1700000001.000100"})
    );
    assert!(recorded.contains("run it"));
    assert!(!recorded.contains(BOT_TOKEN));

    zx_testing::signal(&child, "-TERM").await;
    let output = program::ended_output(child).await;
    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let log: Vec<Value> = json_lines(&stdout(&output));
    assert!(log.iter().all(|line| line["timeMs"].is_u64()), "{log:?}");
    let approval_line = logged(&log, "approval");
    assert_eq!(
        (
            &approval_line["user"],
            &approval_line["result"],
            &approval_line["thread"]
        ),
        (&json!("U2"), &json!("allow_once"), &json!("1700000001.000100"))
    );
    let run_line = logged(&log, "run");
    assert_eq!(
        (&run_line["work"], &run_line["outcome"], &run_line["modelRequests"]),
        (&json!("prompt"), &json!("completed"), &json!(2))
    );
    assert!(!stdout(&output).contains(BOT_TOKEN));
    assert!(!stderr.contains(BOT_TOKEN) && !stderr.contains(APP_TOKEN));
}

#[cfg(unix)]
#[tokio::test]
async fn a_mention_in_a_channel_not_on_the_list_is_refused_and_logged_with_its_sender() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockServer::start(Vec::new()).await;
    let mut slack = FakeSlack::start().await;
    let config = write_im_config(
        dir.path(),
        &VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base)),
    );
    let child = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut socket = slack.socket().await;
    let mut elsewhere = mention("e1", "1700000001.000100", "hello");
    elsewhere["payload"]["event"]["channel"] = json!("C9");
    socket.send(elsewhere).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    let posts = slack.wait_for("chat.postMessage", 1).await;
    assert_eq!(
        (&posts[0].body["channel"], &posts[0].body["text"]),
        (
            &json!("C9"),
            &json!("Not authorized: this chat is not on the service's list.")
        )
    );

    zx_testing::signal(&child, "-TERM").await;
    let output = program::ended_output(child).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let log: Vec<Value> = json_lines(&stdout(&output));
    let line = logged(&log, "unauthorized");
    assert_eq!(
        (&line["platform"], &line["chat"], &line["thread"], &line["user"]),
        (&json!("slack"), &json!("C9"), &json!("1700000001.000100"), &json!("U1"))
    );
    assert!(model.requests().is_empty());
}

#[tokio::test]
async fn im_tells_the_model_how_the_conversation_reaches_people() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockServer::start(vec![Reply::text("done")]).await;
    let mut slack = FakeSlack::start().await;
    let config = write_im_config(
        dir.path(),
        &VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base)),
    );
    let mut child = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let mut socket = slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "hello")).await;
    model.wait_for_requests(1).await;

    // 提示词中的一段，位于装配写的本机信息之后：人们看得到每一步要做什么，看不到工具的输出，
    // 所以要求模型先说要做什么，并让最后的回答能独立成立。
    let system = &model.requests()[0].body["messages"][0];
    assert_eq!(system["role"], json!("system"));
    let prompt = system["content"].as_str().unwrap();
    let (before, section) = prompt.split_once("<conversation>").expect(prompt);
    assert!(before.contains("<environment>"), "{prompt}");
    assert!(
        section.contains("say in a few plain words what you are about to do"),
        "{prompt}"
    );
    assert!(section.contains("What counts is your final answer"), "{prompt}");
    assert!(section.contains("Offer only what your tools let you do"), "{prompt}");
    assert!(section.contains("sender's name"), "{prompt}");
    child.kill().await.unwrap();
}

/// agent `prod` 的指令，内置 agent 都没有这段指令。
const PROD_INSTRUCTIONS: &str = "You only look at production.";

/// 在 [`VALID`] 的基础上也服务 slack:C2，由 agent `prod` 在那里回答。
fn with_prod_chat(slack_api: &str) -> String {
    let served = VALID
        .replace("[slack]\n", &format!("[slack]\napiBase = \"{slack_api}\"\n"))
        .replace("[\"slack:C1\"]", "[\"slack:C1\", \"slack:C2\"]");
    format!("{served}\n[[chats]]\nchat = \"slack:C2\"\nagent = \"prod\"\n")
}

#[tokio::test]
async fn a_chat_with_an_agent_of_its_own_is_answered_by_that_agent() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockServer::start(vec![Reply::text("assistant"), Reply::text("prod")]).await;
    let mut slack = FakeSlack::start().await;
    let config = write_im_config(dir.path(), &with_prod_chat(&slack.api_base));
    let mut command = im(dir.path(), &config, &model.base_url);
    program::write_agent_file(
        &dir.path().join(".zx-agent-home"),
        "prod",
        &program::agent_text("extends = \"assistant\"", PROD_INSTRUCTIONS),
    );
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let mut socket = slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "hello")).await;
    model.wait_for_requests(1).await;
    let mut in_prod = mention("e2", "1700000002.000100", "hello");
    in_prod["payload"]["event"]["channel"] = json!("C2");
    socket.send(in_prod).await;
    model.wait_for_requests(2).await;

    let system = |index: usize| model.requests()[index].body["messages"][0]["content"].to_string();
    assert!(!system(0).contains(PROD_INSTRUCTIONS), "{}", system(0));
    assert!(system(1).contains(PROD_INSTRUCTIONS), "{}", system(1));
    child.kill().await.unwrap();
}

/// 一个 agent 自己的 `zx-im` 进程，在 Slack 上是用户 `user`；测试代替 Slack，在两个这样的进程之间转交消息。
struct AgentProcess {
    user: &'static str,
    slack: FakeSlack,
    socket: Socket,
    model: MockServer,
    /// 随它一起结束的进程与它的目录。
    _child: tokio::process::Child,
    _dir: tempfile::TempDir,
}

/// 两个 agent 所在的线程，由人的第一条消息开始。
const SHARED_THREAD: &str = "1700000001.000100";

impl AgentProcess {
    /// 以 `user` 的身份服务 C1、同伴是用户为 `peer` 的 `name`、模型按 `replies` 回答的进程。
    async fn start(user: &'static str, (peer, name): (&str, &str), replies: Vec<Reply>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let model = MockServer::start(replies).await;
        let mut slack = FakeSlack::start().await;
        slack.script(
            "auth.test",
            vec![Answer::Json(
                json!({"ok": true, "user_id": user, "bot_id": format!("B{user}")}),
            )],
        );
        let served = VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base));
        let peers = format!(
            "\n[[peers]]\nuser = \"slack:{peer}\"\nname = \"{name}\"\ndescription = \"the work of the {name}\"\n"
        );
        let config = write_im_config(dir.path(), &format!("{served}{peers}"));
        let child = im(dir.path(), &config, &model.base_url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let socket = slack.socket().await;
        Self {
            user,
            slack,
            socket,
            model,
            _child: child,
            _dir: dir,
        }
    }

    /// 线程里的消息 `ts` @ 了它：`event` 给出发送者与正文。
    async fn mentioned(&mut self, ts: &str, mut event: Value) {
        event["type"] = json!("app_mention");
        event["channel"] = json!("C1");
        event["ts"] = json!(ts);
        if ts != SHARED_THREAD {
            event["thread_ts"] = json!(SHARED_THREAD);
        }
        let payload = json!({"type": "event_callback", "event_id": format!("Ev{ts}"), "event": event});
        self.socket
            .send(json!({"envelope_id": ts, "type": "events_api", "payload": payload}))
            .await;
        assert_eq!(self.socket.receive().await, json!({"envelope_id": ts}));
    }

    /// 它发出的第 `count` 条消息的正文，发在共同的线程里。
    async fn posted(&self, count: usize) -> String {
        let posts: Vec<ApiCall> = self.slack.wait_for("chat.postMessage", count).await;
        let body = &posts[count - 1].body;
        assert_eq!(body["thread_ts"], json!(SHARED_THREAD));
        body["text"].as_str().unwrap().to_string()
    }

    /// 它的模型收到的第 `count` 个请求中最后一条用户消息。
    async fn last_asked(&self, count: usize) -> String {
        self.model.wait_for_requests(count).await;
        self.model.requests()[count - 1].user_texts().pop().unwrap()
    }
}

#[tokio::test]
async fn two_agents_hand_work_over_and_back_in_a_thread() {
    let request = json!({"agent": "reviewer", "message": "please review the branch fix-login"});
    let mut coder = AgentProcess::start(
        "UCODER",
        ("UREVIEWER", "reviewer"),
        vec![
            Reply::tool_call("c1", "mention_agent", &request),
            Reply::text("asked the reviewer"),
            Reply::text("limited the retries, on fix-login"),
        ],
    )
    .await;
    let mut reviewer = AgentProcess::start(
        "UREVIEWER",
        ("UCODER", "coder"),
        vec![Reply::text("the retries have no limit")],
    )
    .await;

    // 每次运行的第一条消息是状态，之后的才是说给人或对方的。
    let asked = json!({"user": "U1", "text": "<@UCODER> fix the login, then have it reviewed"});
    coder.mentioned(SHARED_THREAD, asked).await;
    let handed_over = coder.posted(2).await;
    assert_eq!(handed_over, "<@UREVIEWER> please review the branch fix-login");
    assert_eq!(coder.posted(3).await, "asked the reviewer");

    let by_coder = json!({"user": coder.user, "bot_id": "BUCODER", "text": handed_over});
    reviewer.mentioned("1700000002.000100", by_coder).await;
    assert_eq!(
        reviewer.last_asked(1).await,
        "coder: please review the branch fix-login"
    );
    let handed_back = reviewer.posted(2).await;
    assert_eq!(handed_back, "<@UCODER> the retries have no limit");

    // 答复之后是给人的结论，不再 @ 对方。
    let by_reviewer = json!({"user": reviewer.user, "bot_id": "BUREVIEWER", "text": handed_back});
    coder.mentioned("1700000003.000100", by_reviewer).await;
    assert_eq!(coder.last_asked(3).await, "reviewer: the retries have no limit");
    assert_eq!(coder.posted(5).await, "limited the retries, on fix-login");
}

/// 操作日志 `log` 中下一行 `type` 为 `kind` 的记录。
#[cfg(unix)]
async fn next_log_line(log: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>, kind: &str) -> Value {
    let found = tokio::time::timeout(WAIT, async {
        while let Some(line) = log.next_line().await.unwrap() {
            let line: Value = serde_json::from_str(&line).unwrap();
            if line["type"] == kind {
                return Some(line);
            }
        }
        None
    });
    match found.await {
        Ok(Some(line)) => line,
        Ok(None) => panic!("the log ended without a {kind} line"),
        Err(_) => panic!("no {kind} line in time"),
    }
}

/// 在 `dir` 中以 `config` 启动、对接 `model` 的 `zx-im`，以及它的操作日志。
#[cfg(unix)]
fn im_with_log(
    dir: &Path,
    config: &Path,
    model: &str,
) -> (
    tokio::process::Child,
    tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) {
    let mut child = im(dir, config, model)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let log = BufReader::new(child.stdout.take().unwrap()).lines();
    (child, log)
}

#[cfg(unix)]
#[tokio::test]
async fn a_sighup_reads_the_lists_again_and_a_broken_file_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockServer::start(vec![Reply::text("hello from C2")]).await;
    let mut slack = FakeSlack::start().await;
    let served = VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base));
    let config = write_im_config(dir.path(), &served);
    let (mut child, mut log) = im_with_log(dir.path(), &config, &model.base_url);
    // 开始服务时才连接：到那时已经在监听信号。
    let mut socket = slack.socket().await;
    let in_c2 = |envelope: &str, ts: &str| {
        let mut mention = mention(envelope, ts, "hello");
        mention["payload"]["event"]["channel"] = json!("C2");
        mention
    };
    socket.send(in_c2("e1", "1700000001.000100")).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    let refused = slack.wait_for("chat.postMessage", 1).await;
    assert_eq!(
        refused[0].body["text"],
        json!("Not authorized: this chat is not on the service's list.")
    );

    std::fs::write(&config, "[access\n").unwrap();
    zx_testing::signal(&child, "-HUP").await;
    let failed = next_log_line(&mut log, "failed").await;
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("the lists stay as they were"),
        "{failed}"
    );

    std::fs::write(
        &config,
        served.replace("[\"slack:C1\"]", "[\"slack:C1\", \"slack:C2\"]"),
    )
    .unwrap();
    zx_testing::signal(&child, "-HUP").await;
    let reloaded = next_log_line(&mut log, "reloaded").await;
    assert_eq!((&reloaded["chats"], &reloaded["approvers"]), (&json!(2), &json!(1)));
    socket.send(in_c2("e2", "1700000002.000100")).await;
    model.wait_for_requests(1).await;
    child.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_sighup_while_the_service_starts_does_not_end_it() {
    let dir = tempfile::tempdir().unwrap();
    // 收下连接却不应答的 MCP 服务器：它被连接时，im.toml 已经读过，而服务还没开始。
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", server.local_addr().unwrap());
    let config = write_im_config(dir.path(), VALID);
    let mut child = zx_im_in(dir.path(), Home::Agent(&mcp_home(dir.path(), &url)))
        .args(["--config", config.to_str().unwrap(), "--model", "mock"])
        .env("ZX_BASE_URL", "http://127.0.0.1:9/v1")
        .env(MCP_TOKEN_VAR, MCP_TOKEN)
        .env("SLACK_APP_TOKEN", APP_TOKEN)
        .env("SLACK_BOT_TOKEN", BOT_TOKEN)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let held = tokio::time::timeout(WAIT, server.accept()).await.unwrap().unwrap();

    zx_testing::signal(&child, "-HUP").await;
    // 连接就此断开：启动以配置错误失败，而不是被信号结束。
    drop((held, server));

    let status = tokio::time::timeout(WAIT, child.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(2), "{status:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_sighup_leaves_a_new_chat_with_an_agent_of_its_own_for_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockServer::start(Vec::new()).await;
    let mut slack = FakeSlack::start().await;
    let served = VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base));
    let config = write_im_config(dir.path(), &served);
    let (mut child, mut log) = im_with_log(dir.path(), &config, &model.base_url);
    // 开始服务时才连接：到那时已经在监听信号。
    let mut socket = slack.socket().await;

    // C2 加入名单，使用 agent `prod`，而这只有启动时才会构建。
    std::fs::write(&config, with_prod_chat(&slack.api_base)).unwrap();
    zx_testing::signal(&child, "-HUP").await;
    let reloaded = next_log_line(&mut log, "reloaded").await;
    assert_eq!(reloaded["chats"], json!(1), "{reloaded}");
    let deferred = next_log_line(&mut log, "deferred").await;
    assert_eq!(
        (&deferred["platform"], &deferred["chat"]),
        (&json!("slack"), &json!("C2"))
    );
    assert!(
        deferred["change"].as_str().unwrap().contains("waits for a restart"),
        "{deferred}"
    );

    // 在那之前这个聊天不在名单上，服务器的 agent 也不回答它。
    let mut in_c2 = mention("e1", "1700000001.000100", "hello");
    in_c2["payload"]["event"]["channel"] = json!("C2");
    socket.send(in_c2).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    let refused = slack.wait_for("chat.postMessage", 1).await;
    assert_eq!(
        refused[0].body["text"],
        json!("Not authorized: this chat is not on the service's list.")
    );
    assert!(model.requests().is_empty());
    child.kill().await.unwrap();
}

#[tokio::test]
async fn settings_the_zx_agent_home_cannot_serve_stop_the_start() {
    let cases = [
        // 没有 agents/prod.md。
        (
            with_prod_chat("http://127.0.0.1:9/api"),
            ["chats \"slack:C2\": agent \"prod\": ", "prod.md does not exist"],
        ),
        // config.toml 里没有这个模型的价格。
        (
            VALID.replace("[sessions]", "[limits]\ndailyCost = 1.0\n\n[sessions]"),
            ["dailyCost needs the prices of the model \"mock\"", "[[models]]"],
        ),
    ];
    for (config, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = write_im_config(dir.path(), &config);
        let output = im(dir.path(), &path, "http://127.0.0.1:9/v1").output().await.unwrap();
        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{config}: {stderr}");
        for part in expected {
            assert!(stderr.contains(part), "{config}: expected {part:?} in {stderr}");
        }
    }
}

/// 在 `dir/repository` 里服务的 `zx-im`，每个线程在 `dir/worktrees` 下自己的 worktree 里工作；agent 的
/// git 命令不必审批。
#[cfg(unix)]
fn im_with_worktrees(dir: &Path, model: &str, slack_api: &str) -> Command {
    let served = VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{slack_api}\"\n"));
    let config = write_im_config(dir, &format!("{served}\n[worktrees]\ndir = \"worktrees\"\n"));
    let mut command = im(dir, &config, model);
    command.arg("--cwd").arg(dir.join("repository"));
    for name in git::GIT_ENV {
        command.env_remove(name);
    }
    let permissions = "[permissions]\nask = [\"bash\"]\nallow = [\"bash(git)\"]";
    write_agent(&dir.join(".zx-agent-home"), "assistant", permissions);
    command
}

#[cfg(unix)]
#[tokio::test]
async fn threads_change_one_repository_without_taking_each_others_changes() {
    let dir = tempfile::tempdir().unwrap();
    let files = [("login.txt", "timeout = 60\n"), ("deps.txt", "v1\n")];
    let repository = git::repository(&dir.path().join("repository"), &files);
    let write = |id, path, content| Reply::tool_call(id, "write_file", &json!({"path": path, "content": content}));
    let model = MockServer::start(vec![
        // 第一个线程改到一半，停下来问一句。
        Reply::bash("a1", "git checkout -q -b fix-login"),
        write("a2", "login.txt", "timeout = 30\n"),
        Reply::text("30 or 90 seconds?"),
        // 这时第二个线程提交它工作目录里的所有改动。
        Reply::bash("b1", "git checkout -q -b upgrade-deps"),
        write("b2", "deps.txt", "v2\n"),
        Reply::bash("b3", "git add --all"),
        Reply::bash("b4", "git commit -q -m upgrade"),
        Reply::text("committed"),
    ])
    .await;
    let mut slack = FakeSlack::start().await;
    let mut child = im_with_worktrees(dir.path(), &model.base_url, &slack.api_base)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut socket = slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "fix the login")).await;
    // 各是一张状态卡片与一条回答。
    slack.wait_for("chat.postMessage", 2).await;
    socket.send(mention("e2", "1700000002.000100", "upgrade deps")).await;
    let posts = slack.wait_for("chat.postMessage", 4).await;
    assert_eq!(posts[3].body["text"], json!("committed"));

    let committed = ["log", "--format=", "--name-only", "main..upgrade-deps"];
    assert_eq!(git::git(&repository, &committed), "deps.txt");
    let status = ["status", "--porcelain", "--branch"];
    assert_eq!(git::git(&repository, &status), "## main");
    let worktrees = dir.path().canonicalize().unwrap().join("worktrees");
    let first = worktrees.join("slack.C1.1700000001=2E000100");
    assert_eq!(git::git(&first, &status), "## fix-login\n M login.txt");
    // 模型读到它在哪里工作，以及那个目录是什么。
    let prompt = model.requests()[0].body["messages"][0]["content"].to_string();
    for part in [
        format!("Working directory: {}", first.display()),
        format!("under {}, it is a git worktree", worktrees.display()),
    ] {
        assert!(prompt.contains(&part), "expected {part:?} in {prompt}");
    }
    child.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn an_expired_worktree_is_removed_at_the_start_and_logged() {
    let dir = tempfile::tempdir().unwrap();
    git::repository(&dir.path().join("repository"), &[("app.txt", "v1\n")]);
    let model = MockServer::start(vec![Reply::text("done")]).await;
    let mut slack = FakeSlack::start().await;
    let mut serve = im_with_worktrees(dir.path(), &model.base_url, &slack.api_base);
    serve.stdout(Stdio::piped()).stderr(Stdio::null());
    let first = serve.spawn().unwrap();
    let mut socket = slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "look around")).await;
    slack.wait_for("chat.delete", 1).await;
    zx_testing::signal(&first, "-TERM").await;
    program::ended_output(first).await;

    // 四天没有人在这个线程里说话：过了默认的三天。
    let worktrees = dir.path().canonicalize().unwrap().join("worktrees");
    let worktree = worktrees.join("slack.C1.1700000001=2E000100");
    let four_days_ago = SystemTime::now() - Duration::from_secs(4 * 24 * 60 * 60);
    let git_file = std::fs::File::options().write(true).open(worktree.join(".git"));
    git_file.unwrap().set_modified(four_days_ago).unwrap();
    let mut second = serve.spawn().unwrap();
    let mut log = BufReader::new(second.stdout.take().unwrap()).lines();
    let removed = next_log_line(&mut log, "worktree_removed").await;
    assert_eq!(
        (&removed["chat"], &removed["thread"], &removed["path"]),
        (&json!("C1"), &json!("1700000001.000100"), &json!(worktree))
    );
    assert!(!worktree.exists());
    second.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn worktrees_need_a_repository_and_commands_that_run_on_this_machine() {
    let in_containers = "execution = \"container\"\n[container]\nimage = \"unused\"";
    let cases = [
        ("", "[worktrees]: the working directory"),
        (in_containers, "[worktrees] needs commands to run on this machine"),
    ];
    for (settings, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("repository")).unwrap();
        let unused = "http://127.0.0.1:9";
        let mut serve = im_with_worktrees(dir.path(), unused, unused);
        let home = dir.path().join(".zx-agent-home");
        program::write_config(&home, &fake_model_config(KEY_VAR, settings, ""));
        let output = serve.output().await.unwrap();
        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{settings}: {stderr}");
        assert!(
            stderr.contains(expected),
            "{settings}: expected {expected:?} in {stderr}"
        );
    }
}

#[tokio::test]
async fn configured_replies_and_card_labels_replace_the_english_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockServer::start(vec![Reply::bash("c1", "echo hi"), Reply::text("done")]).await;
    let mut slack = FakeSlack::start().await;
    let config = write_im_config(
        dir.path(),
        &format!(
            "{VALID}\n[replies]\nworking = \"处理中…\"\n[cardLabels]\ntitle = \"需要审批\"\nallowed = \"已批准\"\n"
        )
        .replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base)),
    );
    let _child = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut socket = slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "run it")).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    let posts = slack.wait_for("chat.postMessage", 2).await;
    assert_eq!(posts[0].body["text"], json!("处理中…"));
    let card = posts[1].body.to_string();
    assert!(card.contains("需要审批"), "{card}");
    // 文件里没写的标签保持默认值。
    assert!(card.contains(r#""text":"Allow""#), "{card}");

    let approval = posts[1].body["blocks"][1]["elements"][0]["value"]
        .as_str()
        .unwrap()
        .to_string();
    socket
        .send(json!({
            "envelope_id": "i1",
            "type": "interactive",
            "payload": {
                "type": "block_actions",
                "user": {"id": "U2"},
                "channel": {"id": "C1"},
                "message": {"ts": "1700000000.000002"},
                "actions": [{"action_id": "zx_allow_once", "value": approval, "type": "button"}],
            },
        }))
        .await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "i1"}));
    let updates = slack.wait_for("chat.update", 2).await;
    let texts: Vec<&Value> = updates.iter().map(|call| &call.body["text"]).collect();
    assert!(texts.contains(&&json!("已批准 (<@U2>)")), "{texts:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_run_of_a_killed_server_goes_on_when_it_starts_again() {
    let dir = tempfile::tempdir().unwrap();
    // 模型先一直不回答，所以服务器被杀时运行仍在进行。
    let model = MockServer::start(vec![Reply::Stall(Vec::new()), Reply::text("late answer")]).await;
    let mut slack = FakeSlack::start().await;
    let config = write_im_config(
        dir.path(),
        &VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base)),
    );
    let mut first = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut socket = slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "wait")).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    model.wait_for_requests(1).await;
    first.kill().await.unwrap();

    let second = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // 原来的状态卡片重新说在进行，有了回答就删掉。
    let status = json!("1700000000.000001");
    let deleted = slack.wait_for("chat.delete", 1).await;
    assert_eq!(deleted[0].body["ts"], status);
    let updates = slack.calls("chat.update");
    assert_eq!((updates.len(), &updates[0].body["ts"]), (1, &status));
    assert_eq!(updates[0].body["text"], "Working…");
    let posts = slack.calls("chat.postMessage");
    assert_eq!((posts.len(), &posts[1].body["text"]), (2, &json!("late answer")));
    // 提问只问了一次。
    let asked = model.requests()[1].body["messages"].to_string();
    assert_eq!(asked.matches("wait").count(), 1, "{asked}");
    zx_testing::signal(&second, "-TERM").await;
    let output = program::ended_output(second).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let log = String::from_utf8(output.stdout).unwrap();
    let mut lines = log.lines().map(|line| serde_json::from_str::<Value>(line).unwrap());
    let resumed = lines.find(|line| line["type"] == "resumed").unwrap();
    assert_eq!((&resumed["chat"], &resumed["times"]), (&json!("C1"), &json!(1)));
    let pending = dir.path().join("sessions/.backlog/pending");
    assert_eq!(std::fs::read_dir(pending).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn what_was_noted_in_one_thread_holds_in_another_and_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let note = json!({"text": "search is for tests"});
    let model = MockServer::start(vec![
        Reply::tool_call("c1", "remember", &note),
        Reply::text("noted"),
        Reply::text("hello"),
    ])
    .await;
    let mut slack = FakeSlack::start().await;
    let config = write_im_config(
        dir.path(),
        &VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base)),
    );
    let mut serve = im(dir.path(), &config, &model.base_url);
    serve.stdout(Stdio::piped()).stderr(Stdio::piped());
    let first = serve.spawn().unwrap();
    let mut socket = slack.socket().await;
    let said = mention("e1", "1700000001.000100", "remember: search is for tests");
    socket.send(said).await;
    // 状态卡片与回答。
    slack.wait_for("chat.postMessage", 2).await;
    zx_testing::signal(&first, "-TERM").await;
    program::ended_output(first).await;

    let second = serve.spawn().unwrap();
    let mut socket = slack.socket().await;
    socket.send(mention("e2", "1700000002.000100", "hi")).await;
    slack.wait_for("chat.postMessage", 4).await;
    let read = model.requests()[2].body["messages"].to_string();
    assert!(
        read.contains("[Notes of this chat.") && read.contains(": search is for tests"),
        "{read}"
    );
    zx_testing::signal(&second, "-TERM").await;
    let output = program::ended_output(second).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[tokio::test]
async fn a_question_to_people_ends_the_run_and_their_choice_starts_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let question = json!({"question": "Restart payment?", "options": ["Restart", "Leave it"]});
    let model = MockServer::start(vec![
        Reply::tool_call("c1", "ask_question", &question),
        Reply::text("left as it is"),
    ])
    .await;
    let mut slack = FakeSlack::start().await;
    let config = write_im_config(
        dir.path(),
        &VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base)),
    );
    let mut child = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut socket = slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "payment is down")).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    // 状态卡片与问题；运行就此结束，卡片收起。
    let card = slack.wait_for("chat.postMessage", 2).await.remove(1).body;
    slack.wait_for("chat.update", 1).await;

    let button = &card["blocks"][1]["elements"][1];
    let click = json!({
        "type": "block_actions",
        "user": {"id": "U2"},
        "channel": {"id": "C1"},
        "message": {"ts": "1700000000.000002", "text": card["text"], "blocks": card["blocks"]},
        "actions": [{"action_id": button["action_id"], "value": button["value"], "type": "button"}],
    });
    socket
        .send(json!({"envelope_id": "i1", "type": "interactive", "payload": click}))
        .await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "i1"}));
    let posts = slack.wait_for("chat.postMessage", 4).await;
    assert_eq!(posts[3].body["text"], "left as it is");
    let asked = model.requests()[1].body["messages"].to_string();
    assert!(
        asked.contains("Leave it\\n[chosen for the question: Restart payment?]"),
        "{asked}"
    );
    child.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_routine_set_up_in_the_chat_is_done_there_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let routine = json!({
        "title": "Hourly check", "prompt": "check the cluster", "cron": "0 * * * *", "timeZone": "Asia/Shanghai",
    });
    let model = MockServer::start(vec![
        Reply::tool_call("c1", "set_routine", &routine),
        Reply::text("I will check every hour"),
        Reply::text("pod api-1 restarted"),
    ])
    .await;
    let mut slack = FakeSlack::start().await;
    let config = write_im_config(
        dir.path(),
        &VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base)),
    );
    let mut first = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut socket = slack.socket().await;
    socket
        .send(mention("e1", "1700000001.000100", "check the cluster every hour"))
        .await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    let posts = slack.wait_for("chat.postMessage", 2).await;
    assert_eq!(posts[1].body["text"], "I will check every hour");
    // 等这次对话处理完，留下的就只有常驻任务。
    let pending = dir.path().join("sessions/.backlog/pending");
    let kept = tokio::time::timeout(WAIT, async {
        loop {
            let files: Vec<_> = std::fs::read_dir(&pending).unwrap().flatten().collect();
            if let [only] = &files[..] {
                return only.path();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let kept = kept.await.expect("the work is not done with in time");
    assert!(kept.to_str().unwrap().contains("routine"), "{}", kept.display());
    first.kill().await.unwrap();

    // 当作停机了很久：上一次做完是 1970 年。
    let mut stored: Value = serde_json::from_str(&std::fs::read_to_string(&kept).unwrap()).unwrap();
    let mut record: Value = serde_json::from_str(stored["record"].as_str().unwrap()).unwrap();
    record["afterMs"] = json!(0);
    stored["record"] = json!(record.to_string());
    std::fs::write(&kept, stored.to_string()).unwrap();

    let second = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // 接着就是这次检查的结果，没有另发状态卡片。
    let posts = slack.wait_for("chat.postMessage", 3).await;
    assert_eq!(
        (&posts[2].body["text"], &posts[2].body["thread_ts"]),
        (&json!("pod api-1 restarted"), &json!("1700000001.000100"))
    );
    zx_testing::signal(&second, "-TERM").await;
    let output = program::ended_output(second).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(kept.is_file(), "the routine stays");
}

#[cfg(unix)]
#[tokio::test]
async fn a_message_a_killed_server_had_not_handled_is_answered_when_it_starts_again() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockServer::start(vec![Reply::text("late answer")]).await;
    let mut slack = FakeSlack::start().await;
    // 第一个服务器读线程时碰到限频，在建对话的会话之前等它过去：消息已保存，还没有被处理。
    // 等待时长在一次调用可等的范围内，否则读取会立即失败。
    slack.script(
        "conversations.replies",
        vec![Answer::RateLimited { retry_after_secs: 15 }],
    );
    let config = write_im_config(
        dir.path(),
        &VALID.replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base)),
    );
    let mut first = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut socket = slack.socket().await;
    // 在别人开的线程里 @ 机器人，这个对话的第一个会话会先读线程。
    socket
        .send(json!({
            "envelope_id": "e1",
            "type": "events_api",
            "payload": {"type": "event_callback", "event_id": "Ev-e1", "event": {
                "type": "app_mention", "user": "U1", "text": "<@UBOT> still there?",
                "ts": "1700000001.000200", "thread_ts": "1700000001.000100", "channel": "C1"
            }},
        }))
        .await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    slack.wait_for("conversations.replies", 1).await;
    first.kill().await.unwrap();
    let pending = dir.path().join("sessions/.backlog/pending");
    let left = |dir: &Path| -> Vec<_> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    };
    assert_eq!(left(&pending), ["slack.C1.1700000001%2E000200.json"]);

    let second = im(dir.path(), &config, &model.base_url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let posts = slack.wait_for("chat.postMessage", 2).await;
    assert_eq!(
        (&posts[1].body["channel"], &posts[1].body["text"]),
        (&json!("C1"), &json!("late answer"))
    );
    zx_testing::signal(&second, "-TERM").await;
    let output = program::ended_output(second).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(left(&pending).is_empty(), "{:?}", left(&pending));
}

const MCP_TOKEN_VAR: &str = "ZX_IM_CLI_TEST_MCP_TOKEN";
const MCP_TOKEN: &str = "mcp-im-secret-5678";

/// `dir` 中的 zx-agent 主目录：其 assistant agent 不启用任何内置工具，config.toml 在 `url` 有一个
/// MCP 服务器，其中 `query` 不需审批即可运行，`range` 需要询问。
fn mcp_home(dir: &Path, url: &str) -> PathBuf {
    let home = dir.join(".zx-agent-home");
    write_agent(
        &home,
        "assistant",
        "tools = []\n[context]\ndiscover = false\n[permissions]\nallow = [\"prom__query\"]\n",
    );
    let server = format!(
        "[[mcp]]\nname = \"prom\"\nurl = \"{url}\"\ntoken = \"${{{MCP_TOKEN_VAR}}}\"\ntools = [\"query\", \"range\"]"
    );
    program::write_config(&home, &fake_model_config(KEY_VAR, &server, ""));
    home
}

#[tokio::test]
async fn im_connects_the_mcp_servers_before_it_serves() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeMcp::start(
        Era::Modern,
        vec![tool("query", "Instant query."), tool("range", "Range query.")],
    )
    .await;
    let model = MockServer::start(Vec::new()).await;
    // 端口 9 上没有监听，所以 Slack 连接一直失败；本测试先停止。
    let config = write_im_config(
        dir.path(),
        "[slack]\napiBase = \"http://127.0.0.1:9/api\"\n[access]\nchats = [\"slack:C1\"]\n\
         approvers = [\"slack:U2\"]\n[sessions]\ndir = \"sessions\"\n",
    );
    let mut child = zx_im_in(dir.path(), Home::Agent(&mcp_home(dir.path(), &fake.url)))
        .args(["--config", config.to_str().unwrap(), "--model", "mock"])
        .env("ZX_BASE_URL", &model.base_url)
        .env(MCP_TOKEN_VAR, MCP_TOKEN)
        .env("SLACK_APP_TOKEN", "xapp-test")
        .env("SLACK_BOT_TOKEN", "xoxb-test")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut seen = Vec::new();
    tokio::time::timeout(WAIT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            let serving = line.starts_with("[im] platforms=");
            seen.push(line);
            if serving {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("zx-im did not start: {seen:?}"));
    child.kill().await.unwrap();
    let mcp = seen.iter().position(|line| line.starts_with("[mcp] prom: prom__query"));
    assert!(mcp.is_some_and(|index| index < seen.len() - 1), "{seen:?}");
    assert!(fake.requests("tools/list").len() >= 2, "{:?}", fake.received());
}

/// 指定测试用 Postgres 的变量；没有它时，需要 Postgres 的测试跳过。
#[cfg(all(unix, feature = "postgres"))]
const TEST_POSTGRES_VAR: &str = "ZX_TEST_POSTGRES_URL";
/// im.toml 中为 Postgres 连接串指定的变量。
#[cfg(all(unix, feature = "postgres"))]
const POSTGRES_URL_VAR: &str = "ZX_IM_CLI_TEST_POSTGRES_URL";

/// 一个部署：几个 `zx-im` 用同一个 [`VALID`]，会话存在测试用 Postgres 的一个独占的新 schema 里，
/// 对接同一个假模型与假 Slack。
#[cfg(all(unix, feature = "postgres"))]
struct Deployment {
    dir: tempfile::TempDir,
    config: PathBuf,
    /// 测试用 Postgres 的连接串，还没有 schema。
    postgres: String,
    schema: String,
    model: MockServer,
    slack: FakeSlack,
}

#[cfg(all(unix, feature = "postgres"))]
impl Deployment {
    /// 模型依次以 `replies` 回答的部署；没有测试库时为 `None`，并在 stderr 上说明。
    async fn new(replies: Vec<Reply>) -> Option<Self> {
        let Some(postgres) = std::env::var(TEST_POSTGRES_VAR).ok().filter(|url| !url.is_empty()) else {
            eprintln!("{TEST_POSTGRES_VAR} is not set: this test of zx-im with Postgres is skipped");
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let slack = FakeSlack::start().await;
        let text = VALID
            .replace("[slack]\n", &format!("[slack]\napiBase = \"{}\"\n", slack.api_base))
            .replace(
                "dir = \"sessions\"",
                &format!("postgresUrl = \"${{{POSTGRES_URL_VAR}}}\""),
            );
        let deployment = Self {
            config: write_im_config(dir.path(), &text),
            dir,
            postgres,
            schema: format!("zx_cli_{:016x}", zx_util::random::random_u64()),
            model: MockServer::start(replies).await,
            slack,
        };
        let create = format!("CREATE SCHEMA {}", deployment.schema);
        deployment.database().await.batch_execute(&create).await.unwrap();
        Some(deployment)
    }

    /// 测试自己到数据库的连接。
    async fn database(&self) -> tokio_postgres::Client {
        let (client, connection) = tokio_postgres::connect(&self.postgres, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        client
    }

    /// 副本 `name` 的连接串；数据库里它的连接叫 `<schema>_<name>`。
    fn url(&self, name: &str) -> String {
        let Self { postgres, schema, .. } = self;
        let separator = if postgres.contains('?') { '&' } else { '?' };
        format!("{postgres}{separator}options=-c%20search_path%3D{schema}&application_name={schema}_{name}")
    }

    /// 启动副本 `name`，stderr 接到管道。
    fn start(&self, name: &str) -> tokio::process::Child {
        im(self.dir.path(), &self.config, &self.model.base_url)
            .env(POSTGRES_URL_VAR, self.url(name))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// 数据库断开副本 `name` 的所有连接，像故障切换时那样。
    async fn disconnect(&self, name: &str) {
        let connections = format!("{}_{name}", self.schema);
        let disconnect = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1";
        let ended = self.database().await.execute(disconnect, &[&connections]).await;
        assert!(ended.unwrap() > 0, "{connections} has no connection");
    }
}

/// `replica` 接下来在 stderr 上说的话。
#[cfg(all(unix, feature = "postgres"))]
fn said_by(replica: &mut tokio::process::Child) -> tokio::io::Lines<BufReader<tokio::process::ChildStderr>> {
    BufReader::new(replica.stderr.take().unwrap()).lines()
}

/// `said`（程序的 stderr）中下一行以 `start` 开头的内容。
#[cfg(all(unix, feature = "postgres"))]
async fn next_said(said: &mut tokio::io::Lines<BufReader<tokio::process::ChildStderr>>, start: &str) -> String {
    let found = tokio::time::timeout(WAIT, async {
        while let Some(line) = said.next_line().await.unwrap() {
            if line.starts_with(start) {
                return Some(line);
            }
        }
        None
    });
    match found.await {
        Ok(Some(line)) => line,
        Ok(None) => panic!("stderr ended without a line starting with {start:?}"),
        Err(_) => panic!("no line starting with {start:?} in time"),
    }
}

#[cfg(all(unix, feature = "postgres"))]
#[tokio::test]
async fn a_standby_sharing_postgres_takes_over_when_the_leader_is_killed_and_goes_on_with_its_work() {
    let replies = vec![
        Reply::text("first answer"),
        Reply::Stall(Vec::new()),
        Reply::text("second answer"),
    ];
    let Some(mut deployment) = Deployment::new(replies).await else {
        return;
    };
    let mut leader = deployment.start("leader");
    let mut socket = deployment.slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "hello")).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    deployment.slack.wait_for("chat.delete", 1).await;

    // 第一个副本为主时，第二个副本等待，不连接 Slack。
    let mut standby = deployment.start("standby");
    let mut said = said_by(&mut standby);
    next_said(&mut said, "[im] another replica leads").await;
    assert_eq!(deployment.slack.calls("apps.connections.open").len(), 1);
    // 重载名单的信号无论发给哪个 Pod，等待的那个也会收到，且不会因此结束。
    zx_testing::signal(&standby, "-HUP").await;
    let mut reply = mention("e2", "1700000002.000100", "and again");
    reply["payload"]["event"]["thread_ts"] = json!("1700000001.000100");
    socket.send(reply).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e2"}));
    // 模型一直不回答，所以主被杀时运行仍在进行。
    deployment.model.wait_for_requests(2).await;
    leader.kill().await.unwrap();

    // 它在下一个任期接手，在对话原来的会话里把这次运行做完。
    assert_eq!(next_said(&mut said, "[im] leading").await, "[im] leading, term 2");
    let posts = deployment.slack.wait_for("chat.postMessage", 4).await;
    let texts: Vec<&Value> = posts.iter().map(|call| &call.body["text"]).collect();
    assert_eq!(texts, ["Working…", "first answer", "Working…", "second answer"]);
    let request = deployment.model.requests()[2].body["messages"].to_string();
    for said in ["hello", "first answer", "and again"] {
        assert!(request.contains(said), "{said}: {request}");
    }
    zx_testing::signal(&standby, "-TERM").await;
    let ended = program::ended(&mut standby).await;
    assert_eq!(ended.code(), Some(0));
}

/// 启动时连上过数据库，所以等待期间断开是运行中的失败，不是用法错误。
#[cfg(all(unix, feature = "postgres"))]
#[tokio::test]
async fn a_standby_that_loses_postgres_while_it_waits_ends_with_the_exit_code_of_a_failure() {
    let Some(mut deployment) = Deployment::new(Vec::new()).await else {
        return;
    };
    let mut leader = deployment.start("leader");
    let _socket = deployment.slack.socket().await;
    let mut standby = deployment.start("standby");
    let mut said = said_by(&mut standby);
    next_said(&mut said, "[im] another replica leads").await;

    deployment.disconnect("standby").await;

    next_said(&mut said, "zx-im: cannot take the lead").await;
    let ended = program::ended(&mut standby).await;
    assert_eq!(ended.code(), Some(1));
    leader.kill().await.unwrap();
}

#[cfg(all(unix, feature = "postgres"))]
#[tokio::test]
async fn a_standby_told_to_stop_while_it_waits_ends_without_an_error() {
    let Some(mut deployment) = Deployment::new(Vec::new()).await else {
        return;
    };
    let mut leader = deployment.start("leader");
    let _socket = deployment.slack.socket().await;
    let mut standby = deployment.start("standby");
    next_said(&mut said_by(&mut standby), "[im] another replica leads").await;

    zx_testing::signal(&standby, "-TERM").await;

    let ended = program::ended(&mut standby).await;
    assert_eq!(ended.code(), Some(0));
    leader.kill().await.unwrap();
}

#[cfg(all(unix, feature = "postgres"))]
#[tokio::test]
async fn a_leader_that_loses_the_lead_says_why_and_ends_with_the_exit_code_of_a_failure() {
    let Some(mut deployment) = Deployment::new(Vec::new()).await else {
        return;
    };
    let mut leader = deployment.start("leader");
    let _socket = deployment.slack.socket().await;

    deployment.disconnect("leader").await;

    let mut said = said_by(&mut leader);
    let why = next_said(&mut said, "zx-im: lost the lead").await;
    assert!(why.contains("the connection that holds the lead"), "{why}");
    let ended = program::ended(&mut leader).await;
    assert_eq!(ended.code(), Some(1));
}

#[cfg(all(unix, feature = "postgres"))]
#[tokio::test]
async fn a_conversation_kept_in_postgres_goes_on_after_a_restart_and_commands_cannot_see_its_url() {
    let replies = vec![
        Reply::bash("c1", &format!("echo url=[${POSTGRES_URL_VAR}]")),
        Reply::text("first answer"),
        Reply::text("second answer"),
    ];
    let Some(mut deployment) = Deployment::new(replies).await else {
        return;
    };

    let first = deployment.start("first");
    let mut socket = deployment.slack.socket().await;
    socket.send(mention("e1", "1700000001.000100", "run it")).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e1"}));
    let posts = deployment.slack.wait_for("chat.postMessage", 2).await;
    let approval = posts[1].body["blocks"][1]["elements"][0]["value"]
        .as_str()
        .unwrap()
        .to_string();
    socket
        .send(json!({
            "envelope_id": "i1",
            "type": "interactive",
            "payload": {
                "type": "block_actions",
                "user": {"id": "U2"},
                "channel": {"id": "C1"},
                "message": {"ts": "1700000000.000002"},
                "actions": [{"action_id": "zx_allow_once", "value": approval, "type": "button"}],
            },
        }))
        .await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "i1"}));
    let posts = deployment.slack.wait_for("chat.postMessage", 3).await;
    assert_eq!(posts[2].body["text"], json!("first answer"));
    // 命令运行时没有存放连接串的变量。
    let result = deployment.model.requests()[1].body["messages"].to_string();
    assert!(result.contains("url=[]"), "{result}");
    zx_testing::signal(&first, "-TERM").await;
    let output = program::ended_output(first).await;
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    // 只有它一个时，立即成为主。
    assert!(said.contains("[im] leading, term 1\n"), "{said}");
    assert!(said.contains("sessions in Postgres\n"), "{said}");
    assert!(!said.contains(&deployment.postgres), "{said}");
    assert!(!deployment.dir.path().join("sessions").exists());

    // 重新启动后，服务器在对话原来的会话里继续，该会话由 Postgres 保存。
    let second = deployment.start("second");
    let mut socket = deployment.slack.socket().await;
    let mut reply = mention("e2", "1700000002.000100", "and again");
    reply["payload"]["event"]["thread_ts"] = json!("1700000001.000100");
    socket.send(reply).await;
    assert_eq!(socket.receive().await, json!({"envelope_id": "e2"}));
    deployment.model.wait_for_requests(3).await;
    let request = deployment.model.requests()[2].body["messages"].to_string();
    assert!(
        request.contains("run it") && request.contains("first answer"),
        "{request}"
    );
    zx_testing::signal(&second, "-TERM").await;
    let output = program::ended_output(second).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}
