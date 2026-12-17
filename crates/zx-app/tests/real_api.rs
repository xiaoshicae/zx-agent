//! 对接真实模型 API 的端到端测试。它们会产生费用，所以要两次明确开启：
//!
//! 1. 每个测试都标了 `#[ignore]`，`cargo test` 从不运行它们；
//! 2. 除非设置了 `ZX_E2E_AUTHORIZED=1`，每个测试都在发出任何请求之前拒绝启动。
//!
//! 只有在 API 所有者同意时才运行：
//!
//! ```text
//! ZX_E2E_AUTHORIZED=1 \
//! ZX_E2E_BASE_URL=https://api.example.com/v1 ZX_E2E_MODEL=model-id ZX_E2E_API_KEY_ENV=NAME_OF_KEY_VARIABLE \
//!     cargo test --test real_api -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! 可选：已知服务器接受对话中途的 system 消息时设 `ZX_E2E_SYSTEM_UPDATES=inline`（默认
//! `collapse`）。每个测试都限制输出 token 与步骤数，并打印 token 用量；使用小模型时，
//! 摘要评估以外的测试合计用几千个 token。测试只使用合成的提示词与临时目录里的文件。
//!
//! 摘要评估 `summaries_over_eight_rounds_of_a_scripted_session` 的花费要高得多：8 次摘要，共读取约
//! 0.5 MiB 的记录。它还需要 `ZX_E2E_EVAL=1`，否则只打印已跳过。没有生成摘要时它失败。
//! `ZX_E2E_SUMMARY_TOKENS` 设置每次摘要的输出预算（默认 `DEFAULT_MAX_SUMMARY_TOKENS`，最多
//! 16384），推理计入输出的模型需要调高它。它把会话文件连同每一轮的摘要保留在临时目录里，
//! 并打印路径。单独运行它：
//!
//! ```text
//! ZX_E2E_AUTHORIZED=1 ZX_E2E_EVAL=1 \
//! ZX_E2E_BASE_URL=https://api.example.com/v1 ZX_E2E_MODEL=model-id ZX_E2E_API_KEY_ENV=NAME_OF_KEY_VARIABLE \
//!     cargo test --test real_api summaries_over_eight_rounds -- --ignored --nocapture
//! ```

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use zx_ai::openai::{BodyOptions, OpenAiCompatible, OpenAiConfig, SystemUpdates};
use zx_ai::{Message, Provider, SystemPrompt};
use zx_app::builtin::executor::{Executor, LocalExecutor};
use zx_app::builtin::policy::{AutoApprove, Rule, RuleMatcher, RulePolicy};
use zx_app::builtin::tools::BashTool;
use zx_core::SessionOptions;
use zx_core::agent::RunLimits;
use zx_core::compaction::{Config, Outcome};
use zx_core::events::{RunOutcome, RunReport};
use zx_core::policy::PolicyDecision;
use zx_testing::summary_eval::evaluate;
use zx_testing::{RunnerSetup, Start, config, fast_retry};

const PAID: &str = "calls a paid model API; needs ZX_E2E_AUTHORIZED=1 and the API owner's consent";

/// 被测的 API，取自环境变量。
struct Endpoint {
    base_url: String,
    model: String,
    api_key_env: String,
    system_updates: SystemUpdates,
}

impl Endpoint {
    /// 除非运行已获授权并完成配置，否则在发出任何请求之前 panic。
    fn from_env() -> Self {
        assert_eq!(
            std::env::var("ZX_E2E_AUTHORIZED").as_deref(),
            Ok("1"),
            "not authorized: this test {PAID}"
        );
        let required = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
        let system_updates = match std::env::var("ZX_E2E_SYSTEM_UPDATES").as_deref() {
            Ok("inline") => SystemUpdates::Inline,
            Ok("collapse") | Err(_) => SystemUpdates::Collapse,
            Ok(other) => panic!("ZX_E2E_SYSTEM_UPDATES must be inline or collapse, not {other:?}"),
        };
        Self {
            base_url: required("ZX_E2E_BASE_URL"),
            model: required("ZX_E2E_MODEL"),
            api_key_env: required("ZX_E2E_API_KEY_ENV"),
            system_updates,
        }
    }

    fn api_key(&self) -> String {
        std::env::var(&self.api_key_env).unwrap_or_else(|_| panic!("{} is not set", self.api_key_env))
    }

    /// 这个端点的 provider，用 `api_key` 认证。
    fn provider(&self, api_key: String) -> OpenAiCompatible {
        OpenAiCompatible::new(OpenAiConfig {
            base_url: self.base_url.clone(),
            api_key: api_key.into(),
            body: BodyOptions {
                system_updates: self.system_updates,
                ..BodyOptions::default()
            },
            ..OpenAiConfig::default()
        })
        .unwrap()
    }

    /// 对接这个端点的 runner，使用工作目录为 `cwd` 的内存会话，预算很小，
    /// 免得行为异常的模型推高费用：每个响应 256 个输出 token、4 个步骤、2 分钟、不重试。
    fn setup(&self, api_key: String, cwd: &Path) -> RunnerSetup {
        let mut config = config(Arc::new(self.provider(api_key)), vec![]);
        config.model = self.model.clone();
        config.max_tokens = Some(256);
        config.system_prompt = SystemPrompt::new(
            "You are a test assistant. Follow the user's instructions exactly and keep answers short.",
        )
        .with_section("environment", &LocalExecutor::default().environment_section(cwd));
        RunnerSetup {
            limits: RunLimits {
                max_model_requests: Some(4),
                timeout: Some(Duration::from_secs(120)),
                ..RunLimits::default()
            },
            session: Start::New(SessionOptions::new(cwd)),
            ..RunnerSetup::new(config)
        }
    }

    /// 带 bash 工具的 `setup`，只运行以 `allowed` 中某一项开头的命令；其他命令要询问，
    /// 因为没有人批准而被拒绝。key 所在的变量对命令隐藏。
    fn setup_with_bash(&self, cwd: &Path, allowed: &[&str]) -> RunnerSetup {
        let mut setup = self.setup(self.api_key(), cwd);
        let bash = BashTool {
            executor: Arc::new(LocalExecutor {
                hidden_env: vec![self.api_key_env.clone()],
            }),
            ..BashTool::default()
        };
        setup.config.tools = vec![Arc::new(bash)];
        let policy = RulePolicy::new(vec![Rule {
            matcher: RuleMatcher::Tool("bash".into()),
            decision: PolicyDecision::Ask("only the allowed programs run".into()),
        }])
        .auto_approve(AutoApprove::new(allowed));
        setup.config.policies.push("policy", Arc::new(policy));
        setup
    }
}

/// 打印一个测试的花费，加 `--nocapture` 才能看到。
fn print_usage(test: &str, report: &RunReport) {
    let usage = &report.usage;
    eprintln!(
        "[real_api] {test}: {} tokens (in {} / out {}), {} model requests, outcome {:?}",
        usage.total_tokens, usage.input, usage.output, report.model_requests, report.outcome
    );
}

#[tokio::test]
#[ignore = "calls a paid model API; needs ZX_E2E_AUTHORIZED=1 and the API owner's consent"]
async fn answers_with_streamed_text_and_reports_usage() {
    let endpoint = Endpoint::from_env();
    let dir = tempfile::tempdir().unwrap();
    let (runner, _) = endpoint.setup(endpoint.api_key(), dir.path()).build().await;

    let report = runner.run("Reply with exactly the word PONG.").await;
    print_usage("text", &report);

    assert_eq!(report.outcome, RunOutcome::Completed, "{:?}", report.error);
    assert!(
        report.final_text.to_uppercase().contains("PONG"),
        "{}",
        report.final_text
    );
    assert!(report.usage.output > 0 && report.usage.total_tokens > 0);
}

#[tokio::test]
#[ignore = "calls a paid model API; needs ZX_E2E_AUTHORIZED=1 and the API owner's consent"]
async fn runs_a_tool_and_answers_from_its_output() {
    let endpoint = Endpoint::from_env();
    let dir = tempfile::tempdir().unwrap();
    let (runner, _) = endpoint.setup_with_bash(dir.path(), &["seq", "wc"]).build().await;

    let prompt = "Use the bash tool to run `seq 1 7 | wc -l`, then reply with the number only.";
    let report = runner.run(prompt).await;
    print_usage("tool round trip", &report);

    assert_eq!(report.outcome, RunOutcome::Completed, "{:?}", report.error);
    assert!(report.final_text.contains('7'), "{}", report.final_text);
    let ran = runner.transcript().messages().into_iter().any(
        |message| matches!(message, Message::ToolResult(result) if !result.is_error && result.content.contains('7')),
    );
    assert!(ran, "the bash tool ran successfully");
}

#[tokio::test]
#[ignore = "calls a paid model API; needs ZX_E2E_AUTHORIZED=1 and the API owner's consent"]
async fn a_policy_denial_reaches_the_model_and_the_run_completes() {
    let endpoint = Endpoint::from_env();
    let dir = tempfile::tempdir().unwrap();
    let (runner, _) = endpoint.setup_with_bash(dir.path(), &["seq"]).build().await;

    let prompt = "Call the bash tool once with the command `ls`, then say in one sentence whether it was blocked.";
    let report = runner.run(prompt).await;
    print_usage("policy denial", &report);

    assert_eq!(report.outcome, RunOutcome::Completed, "{:?}", report.error);
    let denied = runner.transcript().messages().into_iter().any(|message| {
        matches!(message, Message::ToolResult(result) if result.is_error && result.content.starts_with("Not executed: approval denied"))
    });
    assert!(denied, "the model saw a policy denial");
}

#[tokio::test]
#[ignore = "calls a paid model API; needs ZX_E2E_AUTHORIZED=1 and the API owner's consent"]
async fn an_answer_over_the_output_limit_is_reported_as_truncated() {
    let endpoint = Endpoint::from_env();
    let dir = tempfile::tempdir().unwrap();
    let mut setup = endpoint.setup(endpoint.api_key(), dir.path());
    setup.config.max_tokens = Some(16);
    let (runner, _) = setup.build().await;

    let report = runner.run("Count from 1 to 200, separated by spaces.").await;
    print_usage("truncation", &report);

    assert_eq!(report.outcome, RunOutcome::Truncated, "{:?}", report.error);
}

#[tokio::test]
#[ignore = "calls a paid model API; needs ZX_E2E_AUTHORIZED=1 and the API owner's consent"]
async fn a_resumed_session_gives_the_model_the_new_environment() {
    let endpoint = Endpoint::from_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");

    // 第一次运行在 "first-dir"；恢复后的运行切换到 "second-dir"。
    let first_dir = dir.path().join("first-dir");
    std::fs::create_dir(&first_dir).unwrap();
    let (runner, _) = RunnerSetup {
        session: zx_testing::create_session_file(&path, zx_testing::header())
            .await
            .unwrap()
            .into(),
        ..endpoint.setup(endpoint.api_key(), &first_dir)
    }
    .build()
    .await;
    let first = runner.run("Reply with exactly: OK").await;
    print_usage("resume, first run", &first);
    drop(runner);

    let second_dir = dir.path().join("second-dir");
    std::fs::create_dir(&second_dir).unwrap();
    let (runner, _) = RunnerSetup {
        session: zx_testing::open_session_file(&path).await.unwrap().into(),
        ..endpoint.setup(endpoint.api_key(), &second_dir)
    }
    .build()
    .await;
    let prompt = "According to the system prompt, what is the working directory now? Reply with the path only.";
    let second = runner.run(prompt).await;
    print_usage("resume, second run", &second);

    assert_eq!(second.outcome, RunOutcome::Completed, "{:?}", second.error);
    assert!(second.final_text.contains("second-dir"), "{}", second.final_text);
}

#[tokio::test]
#[ignore = "calls a paid model API; needs ZX_E2E_AUTHORIZED=1 and the API owner's consent"]
async fn an_invalid_key_fails_without_retrying() {
    let endpoint = Endpoint::from_env();
    let dir = tempfile::tempdir().unwrap();
    let (runner, _) = RunnerSetup {
        retry: fast_retry(2),
        ..endpoint.setup("zx-e2e-invalid-key".into(), dir.path())
    }
    .build()
    .await;

    let report = runner.run("Reply with exactly: OK").await;
    print_usage("invalid key", &report);

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    let error = report.error.unwrap_or_default();
    assert!(error.starts_with("HTTP 4"), "{error}");
}

/// `zx_testing::summary_eval` 的编排会话，每一轮之后都做摘要。打印每一轮的得分与最终的事实。
/// 没有生成摘要时失败，因为此时得分没有意义；除此之外只断言无论模型怎么回答都成立的内容。
/// 每次摘要使用默认预算，即 `DEFAULT_MAX_SUMMARY_TOKENS` 个输出 token 与 2 分钟，除非
/// `ZX_E2E_SUMMARY_TOKENS` 设置了输出预算。会话文件保留在临时目录里，最先打印该目录的路径。
#[tokio::test]
#[ignore = "calls a paid model API; needs ZX_E2E_AUTHORIZED=1 and the API owner's consent"]
async fn summaries_over_eight_rounds_of_a_scripted_session() {
    if std::env::var("ZX_E2E_EVAL").as_deref() != Ok("1") {
        eprintln!(
            "[real_api] summary evaluation skipped: its 8 summaries read about 0.5 MiB of records; set ZX_E2E_EVAL=1 to run it"
        );
        return;
    }
    let endpoint = Endpoint::from_env();
    // 推理计入输出的模型可能在回答之前就用完默认预算。
    let max_summary_tokens = match std::env::var("ZX_E2E_SUMMARY_TOKENS") {
        Ok(value) => value
            .parse()
            .unwrap_or_else(|_| panic!("ZX_E2E_SUMMARY_TOKENS must be a number of tokens, not {value:?}")),
        Err(_) => Config::default().max_summary_tokens,
    };
    let budget = Config {
        max_summary_tokens,
        ..Config::default()
    };
    // 在这里、在任何请求之前拒绝。
    budget.validate().unwrap();
    // 运行之后保留，失败时也保留，以便在会话文件里读到每一轮的摘要。
    let dir = tempfile::Builder::new()
        .prefix("zx-summary-eval-")
        .tempdir()
        .unwrap()
        .keep();
    eprintln!(
        "[summary eval] session files in {}; at most {max_summary_tokens} output tokens per summary",
        dir.display()
    );
    let provider: Arc<dyn Provider> = Arc::new(endpoint.provider(endpoint.api_key()));

    let seed = zx_testing::create_session_file(&dir.join("summaries.jsonl"), zx_testing::header())
        .await
        .unwrap();
    let evaluation = evaluate(provider, &endpoint.model, budget, seed).await;
    evaluation.print(&endpoint.model);

    // 没有生成的摘要没有得分。
    let not_made: Vec<String> = evaluation
        .rounds
        .iter()
        .enumerate()
        .filter(|(_, round)| round.outcome != Outcome::Completed)
        .map(|(index, round)| {
            format!(
                "round {}: {:?}, {}",
                index + 1,
                round.outcome,
                round.error.as_deref().unwrap_or("no error")
            )
        })
        .collect();
    assert!(
        not_made.is_empty(),
        "summaries that were not made:\n{}",
        not_made.join("\n")
    );
}
