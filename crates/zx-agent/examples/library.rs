//! 把 zx-agent 当作库使用。由宿主（也就是本程序）选择指令、工具、规则与上限：内核没有自己的场景，
//! 默认上限是不限。
//!
//! 运行：ZX_BASE_URL=http://127.0.0.1:11434/v1 ZX_MODEL=<model> cargo run --example library --
//! "task"

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use zx_agent::agent::RunLimits;
use zx_agent::ai::SystemPrompt;
use zx_agent::ai::openai::{OpenAiCompatible, OpenAiConfig};
use zx_agent::builtin::continuation::ContinueOnLength;
use zx_agent::builtin::executor::{Executor, LocalExecutor};
use zx_agent::builtin::policy::{AutoApprove, CommandPolicy, Rule, RuleMatcher, RulePolicy};
use zx_agent::builtin::redact::RedactSecrets;
use zx_agent::builtin::tools::{BashTool, ReadFileTool};
use zx_agent::events::EventKind;
use zx_agent::policy::PolicyDecision;
use zx_agent::{Agent, AgentConfig, SessionOptions};

/// 本宿主的场景：一份有上限、只读的报告，内容是它运行所在的机器。
const INSTRUCTIONS: &str = "You are an agent running without a human operator. Use only the tools \
provided and only read-only commands. Finish with a short report: what you found, and the commands \
whose output shows it.";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let task = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "Report disk and memory usage.".to_string());
    let model = std::env::var("ZX_MODEL").context("ZX_MODEL must name the model")?;
    let cwd = std::env::current_dir()?;
    // 只允许只读的诊断命令：其他命令要询问，而这里没有人能批准。不含 `ps`：在 Linux 上，`ps e`
    // 可能打印用户进程的环境变量，其中就有本进程的 API key。也不含 `sort`，它的
    // `--compress-program` 会运行另一个程序。
    let rules = RulePolicy::new(vec![
        Rule {
            matcher: RuleMatcher::Tool("bash".to_string()),
            decision: PolicyDecision::Ask("only read-only diagnostics run unattended".to_string()),
        },
        Rule {
            matcher: RuleMatcher::Any,
            decision: PolicyDecision::Allow,
        },
    ])
    .auto_approve(AutoApprove::new(["df", "free", "uptime", "head"]));
    // 命令在本机运行，执行环境会向模型描述这一点。key 不能传给命令，否则 `env` 会把它暴露出来。
    let executor = Arc::new(LocalExecutor {
        hidden_env: vec!["OPENAI_API_KEY".to_string()],
    });
    let system_prompt =
        SystemPrompt::new(INSTRUCTIONS).with_section("environment", &executor.environment_section(&cwd));
    let bash = BashTool {
        executor: executor.clone(),
        ..BashTool::default()
    };
    let read_file = ReadFileTool {
        executor,
        ..ReadFileTool::default()
    };

    let api_key = std::env::var("OPENAI_API_KEY").ok();
    let provider = OpenAiCompatible::new(OpenAiConfig {
        base_url: std::env::var("ZX_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".to_string()),
        api_key: api_key.clone().into(),
        ..OpenAiConfig::default()
    })?;
    let mut config = AgentConfig {
        system_prompt,
        tools: vec![Arc::new(bash), Arc::new(read_file)],
        // 无人值守的运行没有人能叫停，所以给它单独设上限。
        limits: RunLimits {
            max_model_requests: Some(30),
            timeout: Some(Duration::from_secs(15 * 60)),
            ..RunLimits::default()
        },
        ..AgentConfig::new(Arc::new(provider), model)
    };
    // 回答停在输出 token 上限时续写一次。
    config
        .hooks
        .push("continue_on_length", Arc::new(ContinueOnLength::new(1)));
    config.policies.push("command_policy", Arc::new(CommandPolicy::new()));
    config.policies.push("permissions", Arc::new(rules));
    config
        .hooks
        .push("redact_secrets", Arc::new(RedactSecrets::new(api_key)));
    // 没有给存储时，agent 把会话保存在内存里；这里的存储放在当前目录。
    let agent = Agent::new(config)?;
    let session = agent.create_session(SessionOptions::new(cwd)).await?;

    // 运行在被读取时才发出请求：先读出它的事件，再读出它的报告。
    let mut run = session.send(task)?;
    while let Some(event) = run.next().await {
        if let EventKind::ToolExecutionStart { tool_name, args, .. } = &event.event {
            eprintln!("[tool] {tool_name} {args}");
        }
    }
    let report = run.wait().await;
    println!("{}", report.final_text);
    eprintln!(
        "outcome: {:?}, model requests: {}, tokens: {}",
        report.outcome, report.model_requests, report.usage.total_tokens
    );
    Ok(())
}
