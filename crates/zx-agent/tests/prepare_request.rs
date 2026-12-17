//! `Hook::prepare_request`（pi: `prepareRequest`）：钩子可以改变单个任务请求的模型或推理级别，
//! 但从不改变其上下文；审计记录每个请求用了什么。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;
use zx_agent::ai::Reasoning;
use zx_agent::ai::faux::{FauxProvider, FauxStep};
use zx_agent::events::{EventKind, RunOutcome};
use zx_agent::hooks::{Hook, HookContext, HookResult, RequestPlan, RequestSettings};
use zx_agent::tools::Tool;
use zx_testing::{EchoTool, RunnerSetup, config, fast_retry, header, replayed_requests};

/// 只在第一个步骤使用 `model` 与高推理级别，并记录它看到的内容。
struct FirstStepUpgrade {
    model: &'static str,
    seen: Arc<Mutex<Vec<(u32, RequestSettings, usize)>>>,
}

#[async_trait]
impl Hook for FirstStepUpgrade {
    async fn prepare_request(&self, plan: &RequestPlan<'_>, _ctx: &HookContext) -> HookResult<Option<RequestSettings>> {
        self.seen
            .lock()
            .unwrap()
            .push((plan.step, plan.settings.clone(), plan.messages.len()));
        Ok((plan.step == 1).then(|| RequestSettings {
            model: self.model.into(),
            reasoning: Some(Reasoning::High),
        }))
    }
}

/// 降低前一个钩子选定的推理级别，保留它选的模型。
struct Lower;

#[async_trait]
impl Hook for Lower {
    async fn prepare_request(&self, plan: &RequestPlan<'_>, _ctx: &HookContext) -> HookResult<Option<RequestSettings>> {
        Ok(plan.settings.reasoning.map(|_| RequestSettings {
            reasoning: Some(Reasoning::Low),
            ..plan.settings.clone()
        }))
    }
}

#[tokio::test]
async fn a_hook_changes_the_model_and_reasoning_of_one_request_and_the_audit_records_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "echo", json!({"text": "hi"})),
        FauxStep::text("done"),
    ]));
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(EchoTool::new("echo"))];
    let mut agent_config = config(provider.clone(), tools);
    let seen = Arc::new(Mutex::new(Vec::new()));
    agent_config.hooks.push(
        "first_turn_upgrade",
        Arc::new(FirstStepUpgrade {
            model: "big-model",
            seen: seen.clone(),
        }),
    );
    let (runner, events) = RunnerSetup {
        session: zx_testing::create_session_file(&path, header()).await.unwrap().into(),
        ..RunnerSetup::new(agent_config)
    }
    .build()
    .await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    let sent: Vec<(String, Option<Reasoning>)> = provider
        .requests()
        .iter()
        .map(|request| (request.model.clone(), request.reasoning))
        .collect();
    // 改动只持续一个请求：第二个步骤恢复为配置的设置。
    assert_eq!(
        sent,
        [
            ("big-model".to_string(), Some(Reasoning::High)),
            ("test-model".to_string(), None)
        ]
    );
    // 钩子看到的是配置的设置，以及即将发送的上下文。
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].0, 1);
    assert_eq!(seen[0].1.model, "test-model");
    assert_eq!(seen[0].2, provider.requests()[0].messages.len());
    let started: Vec<String> = events
        .events()
        .iter()
        .filter_map(|event| match event {
            EventKind::RequestStart { model, .. } => Some(model.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(started, ["big-model", "test-model"]);
    // 每个请求都能从会话文件按它所用的设置重建。
    let replayed = replayed_requests(&zx_testing::read_session_file(&path).unwrap());
    assert_eq!(replayed, provider.requests());
}

#[tokio::test]
async fn hooks_chain_their_changes_in_order() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let mut agent_config = config(provider.clone(), vec![]);
    agent_config.hooks.push(
        "first_turn_upgrade",
        Arc::new(FirstStepUpgrade {
            model: "big-model",
            seen: Arc::default(),
        }),
    );
    agent_config.hooks.push("lower", Arc::new(Lower));
    let (runner, _) = RunnerSetup::new(agent_config).build().await;

    runner.run("go").await;

    let request = &provider.requests()[0];
    assert_eq!(
        (request.model.as_str(), request.reasoning),
        ("big-model", Some(Reasoning::Low))
    );
}

/// 失败，或选择一个空的模型名。
enum Broken {
    Fails,
    EmptyModel,
}

#[async_trait]
impl Hook for Broken {
    async fn prepare_request(
        &self,
        _plan: &RequestPlan<'_>,
        _ctx: &HookContext,
    ) -> HookResult<Option<RequestSettings>> {
        match self {
            Broken::Fails => Err("no model available".into()),
            Broken::EmptyModel => Ok(Some(RequestSettings {
                model: " ".into(),
                reasoning: None,
            })),
        }
    }
}

#[tokio::test]
async fn a_failing_hook_or_an_empty_model_ends_the_run_before_the_request_without_retrying() {
    for (hook, expected) in [
        (Broken::Fails, "prepare_request failed: no model available"),
        (Broken::EmptyModel, "prepare_request failed: chose an empty model"),
    ] {
        let provider = Arc::new(FauxProvider::new([FauxStep::text("must not be requested")]));
        let mut agent_config = config(provider.clone(), vec![]);
        agent_config.hooks.push("hook", Arc::new(hook));
        let (runner, _) = RunnerSetup {
            retry: fast_retry(3),
            ..RunnerSetup::new(agent_config)
        }
        .build()
        .await;

        let report = runner.run("go").await;

        assert_eq!(report.outcome, RunOutcome::Failed);
        assert_eq!(report.retries, 0);
        let error = report.error.unwrap_or_default();
        assert!(error.contains(expected), "{error}");
        assert!(provider.requests().is_empty());
    }
}

struct Panics;

#[async_trait]
impl Hook for Panics {
    async fn prepare_request(
        &self,
        _plan: &RequestPlan<'_>,
        _ctx: &HookContext,
    ) -> HookResult<Option<RequestSettings>> {
        panic!("hook bug");
    }
}

#[tokio::test]
async fn a_panicking_hook_stops_the_attempt_without_crashing_the_run() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("must not be requested")]));
    let mut agent_config = config(provider.clone(), vec![]);
    agent_config.hooks.push("panics", Arc::new(Panics));
    let (runner, _) = RunnerSetup::new(agent_config).build().await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert!(report.error.unwrap_or_default().contains("prepare_request panicked"));
    assert!(provider.requests().is_empty());
}
